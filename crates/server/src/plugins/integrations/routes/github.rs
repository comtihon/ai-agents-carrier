use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Extension, Request, State};
use axum::http::{Method, StatusCode};
use axum::{Json as Body, RequestExt};
use carrier_core::{json, Error, Object};
use carrier_integrations::github::manifest::{CarrierUrls, ManifestRequest};
use carrier_integrations::github::{GitHubSettingsRequest, InstallationView, SetupQuery};

use super::{opened_by_a_person, parts_of, super_admin, verified, Delivery, Integrations, Parts};
use crate::app::Services;
use crate::http::{Admitted, ApiError, ApiResult, App, Json, Param, Params, Proof, Routes, User};
use crate::plugins::integrations::deployment::public_url;
use crate::routes::answer;

const EVENTS: &str = "/integrations/github/events";
const SETUP: &str = "/integrations/github/setup";
const MANIFEST_CALLBACK: &str = "/integrations/github/manifest/callback";
/// GitHub sends no larger delivery.
const DELIVERY_BODY: usize = 25 << 20;

pub(super) fn routes() -> Routes {
    Routes::default()
        .get("/integrations/github", get)
        .put("/integrations/github", save)
        .delete("/integrations/github", delete)
        .post("/integrations/github/test", test)
        .get("/integrations/github/install-url", install_url)
        .open(Method::GET, SETUP, setup_done)
        .post("/integrations/github/manifest", start_manifest)
        .open(Method::GET, MANIFEST_CALLBACK, manifest_done)
        .get("/integrations/github/installations", installations)
        .post("/integrations/github/installations/{id}/refresh", refresh)
        .delete("/integrations/github/installations/{id}", disconnect)
        .get("/integrations/github/policy", policy)
        .put("/integrations/github/policy", save_policy)
        .open(Method::POST, EVENTS, receive)
}

async fn describe(app: &Services, parts: &Parts) -> ApiResult {
    let url = |path| public_url(&app.settings, path);
    answer(parts.github.describe(&url(EVENTS), &url(SETUP)).await?)
}

async fn get(State(app): App, User(caller): User, Extension(parts): Integrations) -> ApiResult {
    super_admin(&caller)?;
    describe(&app, &parts).await
}

async fn save(
    State(app): App,
    User(caller): User,
    Extension(parts): Integrations,
    Json(update): Json<GitHubSettingsRequest>,
) -> ApiResult {
    parts.github.save(&update, super_admin(&caller)?.as_deref()).await?;
    describe(&app, &parts).await
}

async fn delete(User(caller): User, Extension(parts): Integrations) -> ApiResult<StatusCode> {
    super_admin(&caller)?;
    parts.github.delete().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn test(User(caller): User, Extension(parts): Integrations) -> ApiResult {
    super_admin(&caller)?;
    answer(parts.github.test_connection().await)
}

async fn install_url(User(caller): User, Extension(parts): Integrations) -> ApiResult {
    answer(json!({ "url": parts.github.install_url(super_admin(&caller)?.as_deref()).await? }))
}

/// Back to the UI. The fragment survives a login on the way; why something
/// failed is in the log only.
fn to_ui(app: &Services, fragment: &str) -> Admitted {
    let settings = &app.settings.app;
    let ui = settings.ui_base_url.as_ref().filter(|url| !url.is_empty()).unwrap_or(&settings.base_url);
    let location = format!("{}/#{fragment}", ui.trim_end_matches('/'));
    let found = (StatusCode::FOUND, [(axum::http::header::LOCATION, location)]);
    Proof::public("a redirect to the UI that says only whether it worked").admit(found)
}

/// Where GitHub sends the browser after an installation. The sealed state in
/// the query says that a super admin began it.
async fn setup_done(app: Arc<Services>, mut request: Request) -> Result<Admitted, ApiError> {
    opened_by_a_person(&request)?;
    let params = request.extract_parts::<Params>().await?;
    let text = |name| params.text(name).map(str::to_owned);
    let query = SetupQuery {
        installation_id: text("installation_id"),
        setup_action: text("setup_action"),
        state: text("state"),
        code: text("code"),
    };
    let status = match parts_of(&request)?.github.complete_setup(&query).await {
        Ok(status) => status.as_str(),
        Err(error) => {
            tracing::warn!(%error, "connecting a GitHub installation failed");
            "error"
        }
    };
    Ok(to_ui(&app, &format!("github-setup-{status}")))
}

async fn start_manifest(
    State(app): App,
    User(caller): User,
    Extension(parts): Integrations,
    Json(request): Json<ManifestRequest>,
) -> ApiResult {
    let actor = super_admin(&caller)?;
    let urls = CarrierUrls {
        base: app.settings.app.base_url.trim_end_matches('/').to_owned(),
        events: public_url(&app.settings, EVENTS),
        setup: public_url(&app.settings, SETUP),
        manifest_callback: public_url(&app.settings, MANIFEST_CALLBACK),
    };
    answer(parts.github.start_manifest(&request, &urls, actor.as_deref()).await?)
}

/// Where GitHub sends the browser after it created the App; authenticated by
/// its sealed state, too.
async fn manifest_done(app: Arc<Services>, mut request: Request) -> Result<Admitted, ApiError> {
    opened_by_a_person(&request)?;
    let params = request.extract_parts::<Params>().await?;
    let base = app.settings.app.base_url.trim_end_matches('/');
    let github = &parts_of(&request)?.github;
    let status = match github.complete_manifest(params.text("code"), params.text("state"), base).await {
        Ok(_) => "created",
        Err(error) => {
            tracing::warn!(%error, "creating the GitHub App failed");
            "error"
        }
    };
    Ok(to_ui(&app, &format!("github-app-{status}")))
}

async fn installations(User(caller): User, Extension(parts): Integrations) -> ApiResult {
    super_admin(&caller)?;
    let all: Vec<_> = parts.github.installations().await?.into_iter().map(InstallationView::from).collect();
    answer(json!({ "installations": all }))
}

fn not_connected(id: u64) -> Error {
    Error::NotFound(format!("installation {id} is not connected"))
}

async fn refresh(User(caller): User, Extension(parts): Integrations, Param(id): Param<u64>) -> ApiResult {
    super_admin(&caller)?;
    if parts.github.installation(id).await?.is_none() {
        return Err(not_connected(id).into());
    }
    answer(parts.github.refresh_installation(id).await?)
}

async fn disconnect(
    User(caller): User,
    Extension(parts): Integrations,
    Param(id): Param<u64>,
) -> ApiResult<StatusCode> {
    super_admin(&caller)?;
    if !parts.github.remove_installation(id).await? {
        return Err(not_connected(id).into());
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn policy(User(caller): User, Extension(parts): Integrations) -> ApiResult {
    super_admin(&caller)?;
    answer(parts.github.describe_policy().await?)
}

async fn save_policy(User(caller): User, Extension(parts): Integrations, Json(body): Json<Object>) -> ApiResult {
    parts.github.save_policy(&body, super_admin(&caller)?.as_deref()).await?;
    answer(parts.github.describe_policy().await?)
}

async fn receive(_: Arc<Services>, mut request: Request) -> Result<Admitted, ApiError> {
    DefaultBodyLimit::max(DELIVERY_BODY).apply(&mut request);
    let delivery = Delivery::read(request).await?;
    let signature = delivery.header("x-hub-signature-256");
    let proof = verified(delivery.parts.github.verify_signature(&delivery.body, signature).await).ok_or_else(|| {
        tracing::warn!("a GitHub delivery was refused: invalid or missing signature");
        Error::Unauthorized("Invalid or missing X-Hub-Signature-256".into())
    })?;
    let payload = delivery.json(&proof)?;
    if !payload.is_object() {
        return Err(Error::BadRequest("body is not a JSON object".into()).into());
    }
    let event = delivery.header("x-github-event").unwrap_or_default().trim();
    let id = delivery.header("x-github-delivery").map(str::trim).filter(|id| !id.is_empty());
    let accepted = delivery.parts.router.accept(event, id, &payload).await?;
    Ok(proof.admit((StatusCode::ACCEPTED, Body(accepted))))
}

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Extension, Request};
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use axum::{Json as Body, RequestExt};
use carrier_core::{json, Value};
use carrier_integrations::repos::{Keep, RepoInput, RestoreRequest, WebhookAccepted, WebhookProof};
use serde::Deserialize;

use super::{Delivery, Integrations};
use crate::app::Services;
use crate::http::{Admitted, ApiError, ApiResult, Evidence, Json, Param, Params, Proof, Routes, User};
use crate::routes::answer;

/// Largest push notification that is read.
const WEBHOOK_BODY: usize = 5 << 20;

/// Who may use them is decided by `DefinitionRepos`.
pub(super) fn routes() -> Routes {
    Routes::default()
        .get("/definition-repos", list)
        .post("/definition-repos", create)
        .get("/definition-repos/{id}", get)
        .put("/definition-repos/{id}", update)
        .delete("/definition-repos/{id}", delete)
        .post("/definition-repos/{id}/sync", sync)
        .post("/definition-repos/{id}/webhook-secret", rotate_secret)
        .post("/definition-repos/{id}/confirm-deletions", confirm_deletions)
        .get("/definition-repos/{id}/conflicts/{kind}/{item_id}", conflict)
        .post("/definition-repos/{id}/conflicts/{kind}/{item_id}", resolve)
        .get("/definition-repos/{id}/restore", restore_preview)
        .post("/definition-repos/{id}/restore", restore)
        .get("/backup-state", backup_state)
        .open(Method::POST, "/webhooks/definition-repos/{id}", receive)
}

async fn list(User(caller): User, Extension(parts): Integrations) -> ApiResult {
    answer(json!({ "repos": parts.repos.get()?.list(&caller).await? }))
}

async fn create(
    User(caller): User,
    Extension(parts): Integrations,
    Json(body): Json<Value>,
) -> ApiResult<impl IntoResponse> {
    let created = parts.repos.get()?.create(&caller, RepoInput::parse(body)?).await?;
    Ok((StatusCode::CREATED, answer(created)?))
}

async fn get(User(caller): User, Extension(parts): Integrations, Param(id): Param<String>) -> ApiResult {
    answer(parts.repos.get()?.get(&caller, &id).await?)
}

async fn update(
    User(caller): User,
    Extension(parts): Integrations,
    Param(id): Param<String>,
    Json(body): Json<Value>,
) -> ApiResult {
    answer(parts.repos.get()?.update(&caller, &id, RepoInput::parse(body)?).await?)
}

async fn delete(
    User(caller): User,
    Extension(parts): Integrations,
    Param(id): Param<String>,
    params: Params,
) -> ApiResult {
    let keep_items = params.flag("keep_items")?.unwrap_or_default();
    answer(parts.repos.get()?.delete(&caller, &id, keep_items).await?)
}

async fn sync(User(caller): User, Extension(parts): Integrations, Param(id): Param<String>) -> ApiResult {
    answer(parts.repos.get()?.sync_now(&caller, &id).await?)
}

async fn rotate_secret(User(caller): User, Extension(parts): Integrations, Param(id): Param<String>) -> ApiResult {
    answer(parts.repos.get()?.rotate_webhook_secret(&caller, &id).await?)
}

#[derive(Deserialize)]
struct Confirmed {
    items: Vec<String>,
}

async fn confirm_deletions(
    User(caller): User,
    Extension(parts): Integrations,
    Param(id): Param<String>,
    Json(body): Json<Confirmed>,
) -> ApiResult {
    answer(parts.repos.get()?.confirm_deletions(&caller, &id, &body.items).await?)
}

/// Repository, kind and id of an item.
type Item = Param<(String, String, String)>;

async fn conflict(User(caller): User, Extension(parts): Integrations, Param((id, kind, item)): Item) -> ApiResult {
    answer(parts.repos.get()?.conflict_view(&caller, &id, &format!("{kind}:{item}")).await?)
}

#[derive(Deserialize)]
struct Resolution {
    keep: Keep,
}

async fn resolve(
    User(caller): User,
    Extension(parts): Integrations,
    Param((id, kind, item)): Item,
    Json(body): Json<Resolution>,
) -> ApiResult {
    answer(parts.repos.get()?.resolve(&caller, &id, &format!("{kind}:{item}"), body.keep).await?)
}

async fn restore_preview(User(caller): User, Extension(parts): Integrations, Param(id): Param<String>) -> ApiResult {
    answer(parts.repos.get()?.restore_preview(&caller, &id).await?)
}

async fn restore(
    User(caller): User,
    Extension(parts): Integrations,
    Param(id): Param<String>,
    Json(body): Json<RestoreRequest>,
) -> ApiResult {
    answer(parts.repos.get()?.restore(&caller, &id, &body).await?)
}

/// For everybody, about the items they see.
async fn backup_state(User(caller): User, Extension(parts): Integrations, params: Params) -> ApiResult {
    answer(parts.repos.get()?.backup_state(&caller, params.text("kind")).await?)
}

/// Given only to a notification that knew the secret of its repository.
impl Evidence for WebhookAccepted {}

async fn receive(_: Arc<Services>, mut request: Request) -> Result<Admitted, ApiError> {
    let Param(id) = request.extract_parts::<Param<String>>().await?;
    DefaultBodyLimit::max(WEBHOOK_BODY).apply(&mut request);
    let delivery = Delivery::read(request).await.map_err(|error| match error {
        ApiError::Detail(StatusCode::PAYLOAD_TOO_LARGE, _) => {
            ApiError::status(StatusCode::PAYLOAD_TOO_LARGE, "body too large")
        }
        other => other,
    })?;
    let header = |name| delivery.header(name).map(str::to_owned);
    let proof = WebhookProof {
        signature_256: header("x-hub-signature-256"),
        signature: header("x-hub-signature"),
        gitlab_token: header("x-gitlab-token"),
    };
    let accepted = delivery.parts.repos.get()?.webhook(&id, &proof, &delivery.body).await?;
    Ok(Proof::of(&accepted).admit((StatusCode::ACCEPTED, Body(accepted))))
}

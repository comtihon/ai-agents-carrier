use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::response::IntoResponse;
use axum::{Extension, RequestExt};
use carrier_agents::models;
use carrier_auth::bearer;
use carrier_core::model::{AgentDefinition, Permission};
use carrier_core::{json, Error, Result, Value};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use super::model::{About, ConnectedApp};
use super::runs::{self, Order};
use super::service::{Credential, Poll};
use super::AppsApi;
use crate::app::Services;
use crate::http::{Admitted, ApiError, ApiResult, App, Json, Param, Params, Proof, Routes, User};
use crate::plugins::agents::routes::{authorization, client_ip, json_body};

type Api = Extension<Arc<AppsApi>>;

/// Pictures come as base64 in the body.
const RUN_LIMIT: usize = 24 << 20;
const POLL_INTERVAL_S: u32 = 3;
const NO_STORE: [(header::HeaderName, &str); 1] = [(header::CACHE_CONTROL, "no-store")];

pub(super) fn all(api: &Arc<AppsApi>, prefix: &str) -> Routes {
    Routes::default()
        .open(Method::POST, "/apps/connections", open(api, ask))
        .open(Method::GET, "/apps/connections/{id}/poll", open(api, poll))
        .open(Method::POST, "/apps/connections/redeem", open(api, redeem))
        .post("/apps/connections/lookup", lookup)
        .post("/apps/connections/{id}/approve", approve)
        .post("/apps/connections/{id}/deny", deny)
        .post("/apps/keys", create_key)
        .get("/apps", list)
        .user(Method::PATCH, "/apps/{id}", Permission::Write, update)
        .delete("/apps/{id}", delete)
        .open(Method::GET, "/apps/self", open(api, about_self))
        .open(Method::DELETE, "/apps/self", open(api, leave))
        .open(Method::POST, "/apps/self/rotate", open(api, rotate))
        .open_with_limit(Method::POST, "/apps/self/runs", RUN_LIMIT, open(api, start))
        .open(Method::GET, "/apps/self/runs/{id}", open(api, look))
        .open(Method::DELETE, "/apps/self/runs/{id}", open(api, stop))
        .under(prefix)
        .provide(Arc::clone(api))
}

/// `handler` for a route that authenticates its requests itself.
fn open<F, R>(api: &Arc<AppsApi>, handler: F) -> impl Fn(Arc<Services>, Request) -> R + Clone + Send + Sync + 'static
where
    F: Fn(Arc<Services>, Arc<AppsApi>, Request) -> R + Clone + Send + Sync + 'static,
    R: Future<Output = Result<Admitted, ApiError>> + Send + 'static,
{
    let api = Arc::clone(api);
    move |app, request| handler(app, Arc::clone(&api), request)
}

/// The body as `T`. The reason why not never quotes the body: it may hold a
/// key.
async fn parsed<T: DeserializeOwned>(request: Request) -> Result<T, ApiError> {
    let body = json_body(request).await?;
    let described = |e: serde_json::Error| Error::BadRequest(format!("unexpected body (line {})", e.line()));
    serde_json::from_value(body).map_err(|e| described(e).into())
}

fn credential(given: &Credential) -> Value {
    json!({ "status": "approved", "app_id": given.app.id, "name": given.app.name, "token": given.token })
}

// ── connecting ──────────────────────────────────────────────────────────

async fn ask(app: Arc<Services>, api: Arc<AppsApi>, request: Request) -> Result<Admitted, ApiError> {
    let ui = app.settings.app.ui_base_url.as_deref().map(|ui| ui.trim_end_matches('/')).filter(|ui| !ui.is_empty());
    let ui = ui.ok_or_else(|| {
        Error::Unavailable("This carrier has no UI to approve apps in (UI_BASE_URL is not set)".into())
    })?;
    let (parts, body) = request.into_parts();
    let ip = client_ip(&parts);
    let about: About = parsed(Request::from_parts(parts, body)).await?;
    let made = api.apps.ask(about, ip).await?;
    let body = json!({
        "connection_id": made.id,
        "poll_token": made.poll_token,
        "code": made.code,
        "expires_at": made.expires_at,
        "interval_s": POLL_INTERVAL_S,
        "approve_url": format!("{ui}/#connect-app={}.{}", made.id, made.code),
    });
    let proof = Proof::public("any app may ask; it gets nothing until a person approves");
    Ok(proof.admit((StatusCode::CREATED, NO_STORE, axum::Json(body))))
}

async fn poll(_: Arc<Services>, api: Arc<AppsApi>, mut request: Request) -> Result<Admitted, ApiError> {
    let Param(id) = request.extract_parts::<Param<String>>().await?;
    let (parts, _) = request.into_parts();
    let polled = api.apps.poll(&id, bearer(authorization(&parts))).await?;
    let body = match &polled {
        Poll::Pending => json!({ "status": "pending" }),
        Poll::Denied => json!({ "status": "denied" }),
        Poll::Approved(given) => credential(given),
    };
    Ok(Proof::of(&polled).admit((NO_STORE, axum::Json(body))))
}

#[derive(Deserialize)]
struct Redeem {
    key: String,
    #[serde(flatten)]
    about: About,
}

async fn redeem(_: Arc<Services>, api: Arc<AppsApi>, request: Request) -> Result<Admitted, ApiError> {
    let (parts, body) = request.into_parts();
    let ip = client_ip(&parts);
    let Redeem { key, about } = parsed(Request::from_parts(parts, body)).await?;
    let given = api.apps.redeem(&key, about, ip.as_deref()).await?;
    let body = credential(&given);
    Ok(Proof::of(&given).admit((NO_STORE, axum::Json(body))))
}

#[derive(Deserialize)]
struct Lookup {
    id: String,
    code: String,
}

async fn lookup(Extension(api): Api, Json(body): Json<Lookup>) -> ApiResult {
    let request = api.apps.waiting(&body.id, &body.code).await?;
    Ok(axum::Json(json!({
        "id": body.id,
        "kind": request.about.kind,
        "name": request.about.name,
        "url": request.about.url,
        "version": request.about.version,
        "request_ip": request.ip,
        "created_at": request.created_at,
        "expires_at": request.expires_at,
    })))
}

#[derive(Deserialize)]
struct Approve {
    code: String,
    /// The app gets copies of these, without tools.
    agents: Vec<String>,
}

async fn approve(
    State(app): App,
    Extension(api): Api,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<Approve>,
) -> ApiResult {
    let connected = api.apps.approve(&app, &caller, &id, &body.code, &body.agents).await?;
    Ok(axum::Json(present(&connected)))
}

#[derive(Deserialize)]
struct Deny {
    code: String,
}

async fn deny(Extension(api): Api, Param(id): Param<String>, Json(body): Json<Deny>) -> ApiResult {
    api.apps.deny(&id, &body.code).await?;
    Ok(axum::Json(json!({ "status": "denied" })))
}

#[derive(Deserialize)]
struct NewKey {
    agents: Vec<String>,
    #[serde(flatten)]
    about: About,
}

async fn create_key(
    State(app): App,
    Extension(api): Api,
    User(caller): User,
    Json(body): Json<NewKey>,
) -> ApiResult<impl IntoResponse> {
    let (made, key) = api.apps.create_key(&app, &caller, body.about, &body.agents).await?;
    let address = json!({ "url": app.settings.runner_facing_url(), "key": key });
    let encoded = carrier_net::jws::encode(address.to_string());
    let body = json!({ "app": present(&made), "key": format!("carrier_{encoded}") });
    Ok((StatusCode::CREATED, NO_STORE, axum::Json(body)))
}

// ── managing ────────────────────────────────────────────────────────────

/// Without anything of its credential.
fn present(app: &ConnectedApp) -> Value {
    json!({
        "id": app.id,
        "kind": app.kind,
        "name": app.name,
        "url": app.url,
        "version": app.version,
        "workflows": app.workflows,
        "agents": app.agents,
        "connected": !app.secret_hash.is_empty(),
        "key_expires_at": app.key_expires_at,
        "owner_name": app.owner_name,
        "created_at": app.created_at,
        "last_seen": app.last_seen,
    })
}

async fn list(Extension(api): Api, User(caller): User) -> ApiResult {
    Ok(axum::Json(api.apps.list(&caller).await?.iter().map(present).collect()))
}

#[derive(Deserialize)]
struct Allow {
    #[serde(default)]
    workflows: Option<Vec<String>>,
    #[serde(default)]
    agents: Option<Vec<String>>,
}

async fn update(
    State(app): App,
    Extension(api): Api,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<Allow>,
) -> ApiResult {
    let changed = api.apps.allow(&app, &caller, &id, body.workflows, body.agents).await?;
    Ok(axum::Json(present(&changed)))
}

async fn delete(
    State(app): App,
    Extension(api): Api,
    User(caller): User,
    Param(id): Param<String>,
) -> ApiResult<StatusCode> {
    let found = api.apps.get(&caller, &id).await?;
    api.apps.disconnect(&app, &found).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ── as the app ──────────────────────────────────────────────────────────

/// The model an agent uses unless told otherwise.
fn own_model(agent: &AgentDefinition) -> Option<&str> {
    agent.agent_input.get("acp_config_options")?.get("model")?.as_str()
}

async fn agent_of(api: &AppsApi, agent: &AgentDefinition) -> Result<Value> {
    let mut row =
        json!({ "id": agent.id, "name": agent.name, "model": own_model(agent), "models": [], "online": null });
    let runner = match &agent.runner_id {
        Some(id) => api.runners.get(id).await?,
        None => None,
    };
    let Some(runner) = runner else { return Ok(row) };
    if let Some(name) = agent.acp_agent.as_ref().or(runner.default_agent.as_ref()) {
        row["models"] = json!(models::known(&*api.apps.values, &runner.id, name).await?);
    }
    if let Some(hub) = &api.hub {
        row["online"] = hub.is_online(&runner.id).await?.into();
    }
    Ok(row)
}

/// What the app may use, for its admin to choose from.
async fn about_self(app: Arc<Services>, api: Arc<AppsApi>, request: Request) -> Result<Admitted, ApiError> {
    let (parts, _) = request.into_parts();
    let me = api.apps.authenticate(bearer(authorization(&parts))).await?;
    let mut workflows = Vec::new();
    for id in &me.workflows {
        if let Some(workflow) = app.stored_workflows.get(id).await? {
            workflows.push(json!({
                "id": workflow.id,
                "name": workflow.name,
                "description": workflow.description,
                "enabled": workflow.enabled,
            }));
        }
    }
    let mut agents = Vec::new();
    for agent in app.agents.list(&carrier_core::model::Caller::System).await? {
        if me.agents.contains(&agent.id) {
            agents.push(agent_of(&api, &agent).await?);
        }
    }
    let body = json!({
        "id": me.id,
        "kind": me.kind,
        "name": me.name,
        "owner_name": me.owner_name,
        "ui_url": app.settings.app.ui_base_url,
        "workflows": workflows,
        "agents": agents,
    });
    Ok(Proof::of(&me).admit(axum::Json(body)))
}

async fn leave(app: Arc<Services>, api: Arc<AppsApi>, request: Request) -> Result<Admitted, ApiError> {
    let (parts, _) = request.into_parts();
    let me = api.apps.authenticate(bearer(authorization(&parts))).await?;
    api.apps.disconnect(&app, &me).await?;
    Ok(Proof::of(&me).admit(StatusCode::NO_CONTENT))
}

async fn rotate(_: Arc<Services>, api: Arc<AppsApi>, request: Request) -> Result<Admitted, ApiError> {
    let (parts, _) = request.into_parts();
    let me = api.apps.authenticate(bearer(authorization(&parts))).await?;
    let given = api.apps.rotate(&me).await?;
    Ok(Proof::of(&me).admit((NO_STORE, axum::Json(credential(&given)))))
}

async fn start(app: Arc<Services>, api: Arc<AppsApi>, request: Request) -> Result<Admitted, ApiError> {
    let (parts, body) = request.into_parts();
    let me = api.apps.authenticate(bearer(authorization(&parts))).await?;
    let order: Order = parsed(Request::from_parts(parts, body)).await?;
    let id = runs::start(&app, &*api.apps.values, &me, order).await?;
    Ok(Proof::of(&me).admit((StatusCode::ACCEPTED, axum::Json(json!({ "run_id": id })))))
}

async fn look(app: Arc<Services>, api: Arc<AppsApi>, mut request: Request) -> Result<Admitted, ApiError> {
    let Param(id) = request.extract_parts::<Param<String>>().await?;
    let params = request.extract_parts::<Params>().await?;
    let (parts, _) = request.into_parts();
    let me = api.apps.authenticate(bearer(authorization(&parts))).await?;
    let wait = params.text("wait").and_then(|text| text.parse().ok()).map(Duration::from_secs).unwrap_or_default();
    let shown = runs::look(&app, &*api.apps.values, &me, &id, wait).await?;
    Ok(Proof::of(&me).admit(axum::Json(shown)))
}

async fn stop(app: Arc<Services>, api: Arc<AppsApi>, mut request: Request) -> Result<Admitted, ApiError> {
    let Param(id) = request.extract_parts::<Param<String>>().await?;
    let (parts, _) = request.into_parts();
    let me = api.apps.authenticate(bearer(authorization(&parts))).await?;
    runs::stop(&app, &me, &id).await?;
    Ok(Proof::of(&me).admit(StatusCode::NO_CONTENT))
}

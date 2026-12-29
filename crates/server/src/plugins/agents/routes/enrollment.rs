//! Connecting a machine: it asks, a person approves the code it shows, it
//! fetches its credential. What a machine does with that credential later,
//! except for its sockets, is here too.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{header, Method, StatusCode};
use axum::response::IntoResponse;
use axum::RequestExt;
use carrier_agents::model::RunnerEnrollment;
use carrier_agents::runners::{Approval, AuthenticatedRunner, Machines, Poll};
use carrier_auth::bearer;
use carrier_auth::identity::PROOF_HEADER;
use carrier_core::model::{Caller, Visibility};
use carrier_core::{json, Value};
use serde::Deserialize;

use super::{answer, authorization, json_body, open, url_of, AgentApi, Agents};
use crate::app::Services;
use crate::http::{header_text, Admitted, ApiError, ApiResult, App, Evidence, Json, Param, Proof, Routes, User};

/// Given only to whoever has the poll token.
impl Evidence for Poll {}
impl Evidence for AuthenticatedRunner {}

pub fn routes(api: &Arc<AgentApi>) -> Routes {
    Routes::default()
        .open(Method::GET, "/acp/runners/info", info)
        .open(Method::GET, "/acp/runners/install.md", install)
        .open(Method::POST, "/acp/runners/enrollments", open(api, create))
        .open(Method::GET, "/acp/runners/enrollments/{enrollment_id}/poll", open(api, poll))
        .post("/acp/runners/enrollments/lookup", lookup)
        .post("/acp/runners/enrollments/{enrollment_id}/approve", approve)
        .post("/acp/runners/enrollments/{enrollment_id}/deny", deny)
        .open(Method::DELETE, "/acp/runners/self", open(api, delete_self))
        .open(Method::PUT, "/acp/runners/self/device-key", open(api, put_device_key))
}

/// The page where a code is entered, if there is a UI.
fn approve_url(app: &Services) -> Option<String> {
    let ui = app.settings.app.ui_base_url.as_deref().filter(|ui| !ui.is_empty())?;
    Some(format!("{}/#approve-runner", ui.trim_end_matches('/')))
}

async fn info(app: Arc<Services>, _: Request) -> Result<Admitted, ApiError> {
    let body = json!({
        "api": "ai-agents-carrier",
        "runners": app.settings.runners.enabled,
        "ui_url": app.settings.app.ui_base_url,
    });
    Ok(Proof::public("how a machine finds out what this is").admit(axum::Json(body)))
}

async fn install(app: Arc<Services>, _: Request) -> Result<Admitted, ApiError> {
    let place = approve_url(&app).unwrap_or_else(|| "carrier UI → Runners → Approve device".into());
    let text =
        include_str!("install.md").replace("{carrier}", app.settings.runner_facing_url()).replace("{where}", &place);
    let kind = [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")];
    Ok(Proof::public("instructions without anything of this deployment but its address").admit((kind, text)))
}

/// The address an approver is shown and requests are counted by: the last one
/// in the list is what our own ingress added, the others the client chose.
pub(in crate::plugins) fn client_ip(request: &Parts) -> Option<String> {
    if let Some(forwarded) = header_text(&request.headers, "x-forwarded-for").filter(|list| !list.is_empty()) {
        return forwarded.rsplit(',').next().map(|ip| ip.trim().to_owned());
    }
    request.extensions.get::<ConnectInfo<SocketAddr>>().map(|peer| peer.0.ip().to_canonical().to_string())
}

/// Whose wrong codes are counted together.
struct Guesser(String);

impl<S: Send + Sync> FromRequestParts<S> for Guesser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApiError> {
        let subject = parts.extensions.get::<Caller>().and_then(Caller::subject).filter(|s| !s.id.is_empty());
        Ok(Self(match subject {
            Some(subject) => format!("user:{}", subject.id),
            None => format!("ip:{}", client_ip(parts).unwrap_or_default()),
        }))
    }
}

async fn create(app: Arc<Services>, api: Arc<AgentApi>, request: Request) -> Result<Admitted, ApiError> {
    let runners = api.runners()?;
    let (parts, body) = request.into_parts();
    let ip = client_ip(&parts);
    let body = json_body(Request::from_parts(parts, body)).await?;
    let made = runners.enrollments.create(&body, ip.as_deref()).await?;
    let made = json!({
        "enrollment_id": made.enrollment_id,
        "poll_token": made.poll_token,
        "code": made.code,
        "expires_at": made.expires_at,
        "interval_s": made.interval_s,
        "approve_url": approve_url(&app),
    });
    let proof = Proof::public("any machine may ask; it gets nothing until a person approves");
    Ok(proof.admit((StatusCode::CREATED, axum::Json(made))))
}

async fn poll(_: Arc<Services>, api: Arc<AgentApi>, mut request: Request) -> Result<Admitted, ApiError> {
    let runners = api.runners()?;
    let Param(id) = request.extract_parts::<Param<String>>().await?;
    let (parts, _) = request.into_parts();
    let (token, proof) = (bearer(authorization(&parts)), header_text(&parts.headers, PROOF_HEADER));
    let polled = runners.enrollments.poll(&id, token, proof, &url_of(&parts)).await?;
    let admitted = Proof::of(&polled);
    let body = match polled {
        Poll::Pending => json!({ "status": "pending" }),
        Poll::Denied => json!({ "status": "denied" }),
        Poll::Expired => json!({ "status": "expired" }),
        Poll::Consumed => return Err(ApiError::status(StatusCode::GONE, "the credential was already handed out")),
        Poll::Approved { runner_id, runner_name, token } => json!({
            "status": "approved",
            "runner_id": runner_id,
            "runner_name": runner_name,
            "token": token,
        }),
    };
    Ok(admitted.admit(([(header::CACHE_CONTROL, "no-store")], axum::Json(body))))
}

async fn delete_self(_: Arc<Services>, api: Arc<AgentApi>, request: Request) -> Result<Admitted, ApiError> {
    let runners = api.runners()?;
    let (parts, _) = request.into_parts();
    let runner = runners.sockets.authenticate(authorization(&parts)).await?;
    runners.machines.disconnect(&runner).await?;
    Ok(Proof::of(&runner).admit(StatusCode::NO_CONTENT))
}

async fn put_device_key(_: Arc<Services>, api: Arc<AgentApi>, request: Request) -> Result<Admitted, ApiError> {
    let runners = api.runners()?;
    let (parts, body) = request.into_parts();
    let runner = runners.sockets.authenticate(authorization(&parts)).await?;
    let token = bearer(authorization(&parts)).unwrap_or_default();
    let (proof, url) = (header_text(&parts.headers, PROOF_HEADER), url_of(&parts));
    let body = json_body(Request::from_parts(parts.clone(), body)).await?;
    let thumbprint = runners.enrollments.set_device_key(&runner, &body["device_key"], token, proof, &url).await?;
    let body = json!({ "runner_id": runner.id, "device_key_thumbprint": thumbprint });
    Ok(Proof::of(&runner).admit(axum::Json(body)))
}

#[derive(Deserialize)]
struct LookupBody {
    code: String,
}

/// What the approver compares with the machine in front of them.
fn present(request: &RunnerEnrollment) -> Value {
    json!({
        "id": request.id,
        "hostname": request.hostname,
        "os": request.os,
        "arch": request.arch,
        "tz": request.tz,
        "version": request.version,
        "agents": request.agents,
        "default_agent": request.default_agent,
        "request_ip": request.request_ip,
        "created_at": request.created_at,
        "expires_at": request.expires_at,
    })
}

async fn lookup(
    axum::Extension(api): Agents,
    User(caller): User,
    guesser: Guesser,
    Json(body): Json<LookupBody>,
) -> ApiResult {
    let runners = api.runners()?;
    runners.machines.require_enroller(&caller)?;
    answer(present(&runners.enrollments.lookup(&body.code, &guesser.0).await?))
}

#[derive(Deserialize)]
struct DecisionBody {
    code: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    visibility: Option<Visibility>,
    #[serde(default)]
    team_id: Option<String>,
    /// Agents of the machine to add to carrier; `None` = all of them.
    #[serde(default)]
    agents: Option<Vec<String>>,
}

async fn approve(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    guesser: Guesser,
    Param(id): Param<String>,
    Json(body): Json<DecisionBody>,
) -> ApiResult {
    let runners = api.runners()?;
    runners.machines.require_enroller(&caller)?;
    let visibility = body.visibility.unwrap_or(Visibility::Private);
    let ownership = Machines::ownership(&caller, visibility, body.team_id.as_deref())?;
    let approval = Approval { name: body.name, ownership };
    let runner = runners.enrollments.approve(&id, &body.code, &guesser.0, &caller, approval).await?;
    let mut agents = Vec::new();
    for name in &runner.agents {
        if body.agents.as_ref().is_none_or(|wanted| wanted.contains(name)) {
            agents.push(super::runners::create_agent(&app, runners, &caller, &runner, name, None, None).await?);
        }
    }
    tracing::info!(runner = runner.id, hostname = runner.hostname, agents = agents.len(), "runner approved");
    answer(json!({ "runner": super::runners::present(&app, runners, &caller, &runner).await?, "agents": agents }))
}

async fn deny(
    axum::Extension(api): Agents,
    User(caller): User,
    guesser: Guesser,
    Param(id): Param<String>,
    Json(body): Json<DecisionBody>,
) -> ApiResult<impl IntoResponse> {
    let runners = api.runners()?;
    runners.machines.require_enroller(&caller)?;
    runners.enrollments.deny(&id, &body.code, &guesser.0, &caller).await?;
    answer(json!({ "status": "denied" }))
}

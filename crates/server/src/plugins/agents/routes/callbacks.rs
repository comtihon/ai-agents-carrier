//! What a running agent reports: its output, progress and questions.
//!
//! The agent has no user's credential. Each step gets a signed grant that the
//! agent presents. Until `AGENT_CALLBACK_GRANT_REQUIRED` is on, an agent too
//! old to do so is let in without, unless its step has presented a grant
//! before: who proved itself once cannot be impersonated by somebody who
//! merely knows the run's id.

use std::sync::Arc;

use axum::extract::Request;
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use axum::RequestExt;
use carrier_auth::bearer;
use carrier_auth::grants::{CallbackGrant, CallbackKind, GrantRevocation, SignedGrant};
use carrier_auth::identity::{Presented, POD_TOKEN_HEADER, PROOF_HEADER};
use carrier_core::model::{Run, RunKind};
use carrier_core::{json, Error, Object, Value};
use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::{answer, authorization, open, silent, url_of, AgentApi, Agents};
use crate::app::Services;
use crate::http::{header_text, Admitted, ApiError, ApiResult, App, Json, Param, Proof, Routes, User};

pub fn routes(api: &Arc<AgentApi>) -> Routes {
    Routes::default()
        .open(Method::POST, "/runs/{run_id}/agent/output", open(api, output))
        .open(Method::POST, "/runs/{run_id}/agent/question", open(api, question))
        .open(Method::GET, "/runs/{run_id}/agent/input", open(api, input))
        .open(Method::POST, "/runs/{run_id}/agent/progress", open(api, progress))
        .post("/runs/{run_id}/agent/reply", reply)
}

/// One line per callback: how the agent proved itself, and the outcome. Never
/// the grant.
struct Audit<'a> {
    run_id: &'a str,
    kind: CallbackKind,
}

impl Audit<'_> {
    fn log(&self, auth: &str, step_id: Option<&str>, bound_to: Option<&Value>, identity: Option<&str>, outcome: &str) {
        let record = json!({
            "auth": auth,
            "bound_to": bound_to,
            "identity": identity.filter(|text| !text.is_empty()),
            "kind": self.kind,
            "outcome": outcome,
            "run_id": self.run_id,
            "step_id": step_id.filter(|text| !text.is_empty()),
        });
        tracing::info!("callback_audit {record}");
    }
}

/// Remembers that a step has presented a grant.
fn seen_key(run_id: &str, step_id: Option<&str>) -> String {
    format!("cbseen:{run_id}:{}", step_id.filter(|id| !id.is_empty()).unwrap_or("_unscoped"))
}

const REQUIRED: &str = "Agent callback grant required";

async fn authorize(app: &Services, request: &Parts, run: &Run, kind: CallbackKind) -> Result<Proof, ApiError> {
    let audit = Audit { run_id: &run.id, kind };
    let seen = app.store.repository::<GrantRevocation>();
    let refuse = |why: &str| Err(Error::Unauthorized(why.into()).into());
    let current = run.current_step.as_deref();

    if let Some(token) = bearer(authorization(request)).filter(|token| CallbackGrant::looks_like(token)) {
        let key = app.settings.callback_grant_key().map(|key| key.expose());
        let Some(grant) = CallbackGrant::verify(token, key) else {
            audit.log("grant", None, None, None, "rejected: invalid grant");
            return refuse("Invalid agent callback grant");
        };
        let step_id = Some(grant.step_id.as_str());
        let mismatch = if grant.envelope.run_id != run.id {
            Some("rejected: grant is for another run")
        } else if !grant.kinds.contains(&kind) {
            Some("rejected: grant does not allow this kind of callback")
        } else {
            None
        };
        if let Some(why) = mismatch {
            audit.log("grant", step_id, None, None, why);
            return refuse("Invalid agent callback grant");
        }
        let bound_to = grant.envelope.cnf.get("kind");
        let url = url_of(request);
        let presented = Presented {
            token,
            method: request.method.as_str(),
            url: &url,
            pod_token: header_text(&request.headers, POD_TOKEN_HEADER),
            proof: header_text(&request.headers, PROOF_HEADER),
        };
        let identity = match app.sender.check(&grant.envelope.cnf, presented).await {
            Ok(identity) => identity,
            Err(error) => {
                audit.log("grant", step_id, bound_to, None, &format!("identity: {error}"));
                return Err(Error::Forbidden("Agent identity not verified".into()).into());
            }
        };
        if current.is_some_and(|current| !grant.step_id.is_empty() && current != grant.step_id) {
            // Parallel branches have several agents at work, and the run names
            // only one of their steps.
            tracing::info!(
                run = run.id,
                step = grant.step_id,
                current,
                "callback of a step that is not the current one"
            );
        }
        let expires_at = DateTime::from_timestamp(grant.envelope.expires_at, 0).unwrap_or_else(Utc::now);
        seen.put(&GrantRevocation { id: seen_key(&run.id, step_id), expires_at }).await?;
        audit.log("grant", step_id, bound_to, Some(&identity), "ok");
        return Ok(Proof::grant(&grant));
    }

    let config = &app.settings.agent_grants;
    if config.callback_required || config.identity_required {
        audit.log("none", current, None, None, "rejected: grant required");
        return refuse(REQUIRED);
    }
    // The database removes expired entries late.
    let presented_before =
        seen.get(&seen_key(&run.id, current)).await?.is_some_and(|entry| entry.expires_at > Utc::now());
    if presented_before {
        audit.log("none", current, None, None, "rejected: step already used a grant");
        return refuse(REQUIRED);
    }
    audit.log("run_id-only", current, None, None, "ok");
    Ok(Proof::public("agents without a grant are accepted until AGENT_CALLBACK_GRANT_REQUIRED is on"))
}

/// The run a callback is about, once it is allowed.
async fn admit(
    app: &Services,
    api: &AgentApi,
    request: &mut Request,
    kind: CallbackKind,
) -> Result<(Proof, Run), ApiError> {
    let Param(run_id) = request.extract_parts::<Param<String>>().await?;
    let run = api.callbacks.runs.get(&run_id).await?;
    let run = run.ok_or_else(|| Error::NotFound("Run not found".into()))?;
    let (parts, body) = std::mem::take(request).into_parts();
    let proof = authorize(app, &parts, &run, kind).await;
    *request = Request::from_parts(parts, body);
    Ok((proof?, run))
}

async fn body<T: serde::de::DeserializeOwned + Send + 'static>(request: Request) -> Result<T, ApiError> {
    let Json(body) = request.extract::<Json<T>, _>().await?;
    Ok(body)
}

#[derive(Deserialize)]
struct OutputBody {
    output: Object,
}

async fn output(app: Arc<Services>, api: Arc<AgentApi>, mut request: Request) -> Result<Admitted, ApiError> {
    let (proof, run) = admit(&app, &api, &mut request, CallbackKind::Output).await?;
    let OutputBody { output } = body(request).await?;
    let done = api.callbacks.output(&run.id, output).await?;
    Ok(proof.admit((StatusCode::ACCEPTED, axum::Json(done))))
}

#[derive(Deserialize)]
struct QuestionBody {
    question: String,
    #[serde(default)]
    options: Option<Vec<String>>,
}

async fn question(app: Arc<Services>, api: Arc<AgentApi>, mut request: Request) -> Result<Admitted, ApiError> {
    let (proof, run) = admit(&app, &api, &mut request, CallbackKind::Question).await?;
    let QuestionBody { question, options } = body(request).await?;
    // The dynamic step finds the question of its job on the run, and answers
    // it or asks a person itself.
    let job = run.kind == RunKind::Job && run.parent_run_id.is_some();
    let callbacks = if job { silent(&api.callbacks) } else { api.callbacks.clone() };
    let stored = callbacks.question(&run.id, &question, options).await?;
    Ok(proof.admit((StatusCode::ACCEPTED, axum::Json(stored))))
}

async fn input(app: Arc<Services>, api: Arc<AgentApi>, mut request: Request) -> Result<Admitted, ApiError> {
    let (proof, run) = admit(&app, &api, &mut request, CallbackKind::Input).await?;
    Ok(match api.callbacks.input(&run.id).await? {
        Some(input) => proof.admit(axum::Json(input)),
        None => {
            let detail = json!({ "detail": "No answer received within the timeout period" });
            proof.admit((StatusCode::REQUEST_TIMEOUT, axum::Json(detail)))
        }
    })
}

#[derive(Deserialize)]
struct ProgressBody {
    message: String,
}

async fn progress(app: Arc<Services>, api: Arc<AgentApi>, mut request: Request) -> Result<Admitted, ApiError> {
    let (proof, run) = admit(&app, &api, &mut request, CallbackKind::Progress).await?;
    let ProgressBody { message } = body(request).await?;
    let noted = api.callbacks.progress(&run.id, &message).await?;
    Ok(proof.admit((StatusCode::ACCEPTED, axum::Json(noted))))
}

#[derive(Deserialize)]
struct ReplyBody {
    answer: String,
}

/// A person answers. Who may see the run may do that.
async fn reply(
    axum::extract::State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Param(run_id): Param<String>,
    Json(body): Json<ReplyBody>,
) -> ApiResult<impl IntoResponse> {
    app.runs.get(&caller, &run_id).await?;
    Ok((StatusCode::ACCEPTED, answer(api.callbacks.reply(&run_id, &body.answer).await?)?))
}

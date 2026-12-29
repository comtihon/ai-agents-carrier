//! Shared memory: settings of the global brain and of the teams', and gbrain's
//! wake push.

use std::sync::Arc;

use axum::extract::{Extension, Request, State};
use axum::http::{Method, StatusCode};
use axum::Json as Body;
use carrier_core::json;
use carrier_core::model::Caller;
use carrier_core::Error;
use carrier_integrations::gbrain::{Brain, BrainSettingsRequest, ServerJobRequest, WakeAccepted, WakeHeaders};

use super::{dependents, seed, super_admin, Delivery, Integrations, Parts};
use crate::app::Services;
use crate::http::{Admitted, ApiError, ApiResult, App, Evidence, Json, Param, Proof, Routes, User};
use crate::routes::answer;

pub(super) fn routes() -> Routes {
    Routes::default()
        .get("/integrations/gbrain", get)
        .put("/integrations/gbrain", save)
        .delete("/integrations/gbrain", delete)
        .get("/integrations/gbrain/brains", list)
        .get("/integrations/gbrain/server-jobs", server_jobs)
        .put("/integrations/gbrain/server-jobs/{job}", enable_server_job)
        .get("/integrations/gbrain/teams/{id}", get_team)
        .put("/integrations/gbrain/teams/{id}", save_team)
        .delete("/integrations/gbrain/teams/{id}", delete_team)
        .open(Method::POST, "/integrations/gbrain/wake", wake)
}

async fn store(app: &Services, brain: &Brain, caller: &Caller, update: &BrainSettingsRequest) -> ApiResult {
    brain.save(update, super_admin(caller)?.as_deref()).await?;
    seed(app).await;
    answer(brain.describe().await?)
}

async fn get(User(caller): User, Extension(parts): Integrations) -> ApiResult {
    super_admin(&caller)?;
    answer(parts.brains.global().describe().await?)
}

async fn save(
    State(app): App,
    User(caller): User,
    Extension(parts): Integrations,
    Json(update): Json<BrainSettingsRequest>,
) -> ApiResult {
    store(&app, parts.brains.global(), &caller, &update).await
}

async fn delete(User(caller): User, Extension(parts): Integrations) -> ApiResult<StatusCode> {
    super_admin(&caller)?;
    parts.brains.global().delete().await?;
    dependents::deleted(&parts, "gbrain").await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The brains the caller's workflows can use: all of them for a super admin,
/// else the global one and that of the caller's team.
async fn list(User(caller): User, Extension(parts): Integrations) -> ApiResult {
    let everything = super_admin(&caller).is_ok();
    let own: Vec<String> =
        caller.subject().and_then(|s| s.team.as_ref()).map(|(id, _)| id.clone()).into_iter().collect();
    let brains = parts.brains.list((!everything).then_some(own.as_slice())).await?;
    answer(json!({ "brains": brains, "can_configure": everything }))
}

/// Which brains the server-wide jobs are enabled for.
async fn server_jobs(User(caller): User, Extension(parts): Integrations) -> ApiResult {
    super_admin(&caller)?;
    answer(parts.server_jobs.describe().await?)
}

async fn enable_server_job(
    User(caller): User,
    Extension(parts): Integrations,
    Param(job): Param<String>,
    Json(update): Json<ServerJobRequest>,
) -> ApiResult {
    let actor = super_admin(&caller)?;
    parts.server_jobs.enable(&job, &update, actor.as_deref()).await?;
    answer(parts.server_jobs.describe().await?)
}

/// The brain of a team that exists, for a super admin.
async fn of_team(app: &Services, parts: &Parts, caller: &Caller, id: &str) -> Result<Arc<Brain>, ApiError> {
    super_admin(caller)?;
    let team = app.directory.team(id).await?.ok_or_else(|| Error::NotFound(format!("Team {id} not found")))?;
    Ok(parts.brains.team(&team.id).await)
}

async fn get_team(
    State(app): App,
    User(caller): User,
    Extension(parts): Integrations,
    Param(id): Param<String>,
) -> ApiResult {
    answer(of_team(&app, &parts, &caller, &id).await?.describe().await?)
}

async fn save_team(
    State(app): App,
    User(caller): User,
    Extension(parts): Integrations,
    Param(id): Param<String>,
    Json(update): Json<BrainSettingsRequest>,
) -> ApiResult {
    let brain = of_team(&app, &parts, &caller, &id).await?;
    store(&app, &brain, &caller, &update).await
}

async fn delete_team(
    State(app): App,
    User(caller): User,
    Extension(parts): Integrations,
    Param(id): Param<String>,
) -> ApiResult<StatusCode> {
    of_team(&app, &parts, &caller, &id).await?.delete().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Given only to a push whose signature, age and nonce were checked.
impl Evidence for WakeAccepted {}

/// "Look at the outbox now." It carries no work.
async fn wake(_: Arc<Services>, request: Request) -> Result<Admitted, ApiError> {
    let delivery = Delivery::read(request).await?;
    let headers = WakeHeaders {
        timestamp: delivery.header("x-gbrain-timestamp"),
        nonce: delivery.header("x-gbrain-nonce"),
        signature: delivery.header("x-gbrain-signature"),
    };
    let accepted = delivery.parts.brain_events.accept_wake(headers, &delivery.body).await.inspect_err(|error| {
        tracing::warn!(%error, "a gbrain wake was refused");
    })?;
    Ok(Proof::of(&accepted).admit((StatusCode::ACCEPTED, Body(accepted))))
}

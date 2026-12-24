//! What agents wait for: a free slot of a runtime, or its usage limit.

use axum::extract::State;
use carrier_agents::concurrency::Viewer;
use carrier_core::{json, Error};
use serde::Deserialize;

use super::{answer, Agents};
use crate::http::{ApiResult, App, Json, Params, Routes, User};
use crate::plugins::agents::ports::Rules;

pub fn routes() -> Routes {
    Routes::default()
        .get("/agent-runtimes/concurrency", concurrency)
        .get("/quota-locks", locks)
        .post("/quota-locks/resume", resume)
}

async fn concurrency(State(app): App, axum::Extension(api): Agents, User(caller): User, params: Params) -> ApiResult {
    let viewer = Viewer {
        caller: &caller,
        visibility: &Rules,
        workflows: &*app.stored_workflows,
        policy: &*api.access,
    };
    answer(api.slots.view(params.text("key"), &viewer).await?)
}

async fn locks(axum::Extension(api): Agents) -> ApiResult {
    answer(json!({ "locks": api.queue.list().await? }))
}

#[derive(Deserialize)]
struct ResumeBody {
    /// `agent:<id>`, `runner:<id>:<agent>`, `pool:<id>` or `llm:<provider>`.
    key: String,
}

async fn resume(axum::Extension(api): Agents, Json(body): Json<ResumeBody>) -> ApiResult {
    if !api.release.resume_now(&body.key).await? {
        return Err(Error::NotFound(format!("No quota lock for runtime '{}'", body.key)).into());
    }
    let lock = api.queue.list().await?.into_iter().find(|lock| lock.id == body.key);
    answer(json!({ "key": body.key, "lock": lock }))
}

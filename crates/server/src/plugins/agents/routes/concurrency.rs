//! Concurrency limits of workflows, agents and runtimes as one list. Each is
//! a setting of its item, and changing it takes the rights to edit that item.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use carrier_agents::concurrency::{LimitKey, Overview, Viewer};
use carrier_agents::runners::RunnerChange;
use carrier_auth::access::ScopeRequest;
use carrier_core::model::{AgentDefinition, Caller, Permission, WorkflowDefinition};
use carrier_core::{Error, Result, Value};
use serde::Deserialize;

use super::{answer, AgentApi, Agents};
use crate::app::Services;
use crate::http::{ApiResult, App, Json, Param, Params, Routes, User};
use crate::plugins::agents::ports::Rules;
use crate::routes::managed;

pub fn routes() -> Routes {
    Routes::default()
        .get("/concurrency/limits", list)
        .post("/concurrency/limits", create)
        .put("/concurrency/limits/{key}", update)
        // It changes the item and deletes nothing.
        .user(Method::DELETE, "/concurrency/limits/{key}", Permission::Write, delete)
}

async fn overview(app: &Services, api: &AgentApi, caller: &Caller, only: Option<&LimitKey>) -> Result<Overview> {
    let viewer = Viewer { caller, visibility: &Rules, workflows: &*app.stored_workflows, policy: &*api.access };
    api.slots.overview(only, &viewer, &api.copied).await
}

/// The limit `key`, if it exists and the caller can see it.
async fn find(app: &Services, api: &AgentApi, caller: &Caller, key: &LimitKey) -> Result<Option<Value>> {
    let Overview { workflows, agents, runtimes } = overview(app, api, caller, Some(key)).await?;
    Ok(workflows.into_iter().chain(agents).chain(runtimes).next())
}

async fn existing(app: &Services, api: &AgentApi, caller: &Caller, key: &LimitKey) -> Result<Value> {
    find(app, api, caller, key).await?.ok_or_else(|| no_limit(&key.to_string()))
}

/// The limit `key` for somebody about to change it. Asked for here as well
/// as by the item, which takes a change to the same value for none.
async fn changeable(app: &Services, api: &AgentApi, caller: &Caller, key: &LimitKey) -> Result<()> {
    let limit = existing(app, api, caller, key).await?;
    if limit["can_edit"] == true {
        return Ok(());
    }
    Err(Error::Forbidden(match limit["source"]["repo"].as_str() {
        Some(repo) => format!("You may not change the limit '{key}' here; it comes from the repository {repo}"),
        None => format!("You may not change the limit '{key}'"),
    }))
}

fn no_limit(key: &str) -> Error {
    Error::NotFound(format!("No concurrency limit '{key}'"))
}

fn parse(key: &str) -> Result<LimitKey> {
    LimitKey::parse(key).ok_or_else(|| no_limit(key))
}

async fn list(State(app): App, axum::Extension(api): Agents, User(caller): User, params: Params) -> ApiResult {
    let only = params.text("key").filter(|key| !key.is_empty()).map(parse).transpose()?;
    let mut found = overview(&app, &api, &caller, only.as_ref()).await?;
    match params.text("kind").filter(|kind| !kind.is_empty()) {
        None => {}
        Some("workflow") => found = Overview { workflows: found.workflows, ..Overview::default() },
        Some("agent") => found = Overview { agents: found.agents, ..Overview::default() },
        Some("runtime") => found = Overview { runtimes: found.runtimes, ..Overview::default() },
        Some(other) => {
            return Err(Error::Invalid(format!("kind is workflow, agent or runtime, not '{other}'")).into());
        }
    }
    answer(found)
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum NewLimit {
    Workflow { workflow_id: String, limit: NonZeroU32 },
    Agent { agent_id: String, limit: NonZeroU32 },
    Runtime { runner_id: String, acp_agent: String, limit: NonZeroU32 },
}

async fn create(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Json(body): Json<NewLimit>,
) -> ApiResult<impl IntoResponse> {
    let (key, limit) = match body {
        NewLimit::Workflow { workflow_id, limit } => (LimitKey::Workflow(workflow_id), limit),
        NewLimit::Agent { agent_id, limit } => (LimitKey::Agent(agent_id), limit),
        NewLimit::Runtime { runner_id, acp_agent, limit } => {
            (LimitKey::Runner { runner_id, acp_agent: acp_agent.trim().to_owned() }, limit)
        }
    };
    if find(&app, &api, &caller, &key).await?.is_some() {
        return Err(Error::Conflict(format!("'{key}' has a concurrency limit already; change that one")).into());
    }
    set(&app, &api, &caller, &key, Some(limit)).await?;
    Ok((StatusCode::CREATED, answer(existing(&app, &api, &caller, &key).await?)?))
}

#[derive(Deserialize)]
struct Changed {
    limit: NonZeroU32,
}

async fn update(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Param(key): Param<String>,
    Json(body): Json<Changed>,
) -> ApiResult {
    let key = parse(&key)?;
    changeable(&app, &api, &caller, &key).await?;
    set(&app, &api, &caller, &key, Some(body.limit)).await?;
    answer(existing(&app, &api, &caller, &key).await?)
}

async fn delete(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Param(key): Param<String>,
) -> ApiResult<StatusCode> {
    let key = parse(&key)?;
    changeable(&app, &api, &caller, &key).await?;
    set(&app, &api, &caller, &key, None).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Write the limit where it belongs. The item's own rules decide whether the
/// caller may.
async fn set(
    app: &Arc<Services>,
    api: &AgentApi,
    caller: &Caller,
    key: &LimitKey,
    limit: Option<NonZeroU32>,
) -> Result<()> {
    let limit = limit.map(NonZeroU32::get);
    let scope = ScopeRequest::default();
    match key {
        LimitKey::Workflow(id) => {
            let change = |stored: WorkflowDefinition| async move {
                if stored.readonly {
                    return Err(Error::Forbidden(format!("Workflow '{}' is read-only", stored.id)));
                }
                Ok(WorkflowDefinition { max_concurrency: limit, ..stored })
            };
            managed::edit(&app.managed, &app.workflows, caller, id, &scope, change).await.map(drop)
        }
        LimitKey::Agent(id) => {
            let change =
                |stored: AgentDefinition| async move { Ok(AgentDefinition { max_concurrency: limit, ..stored }) };
            managed::edit(&app.managed, &app.agents, caller, id, &scope, change).await.map(drop)
        }
        LimitKey::Runner { runner_id, acp_agent } => {
            let agent_concurrency = Some(BTreeMap::from([(acp_agent.clone(), limit)]));
            let change = RunnerChange { agent_concurrency, ..RunnerChange::default() };
            api.runners()?.machines.change(caller, runner_id, &change).await?;
            api.copied.forget(key).await
        }
    }
}

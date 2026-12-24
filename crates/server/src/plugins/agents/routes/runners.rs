//! Connected machines, as people see and manage them.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use carrier_agents::model::Runner;
use carrier_agents::runners::{Machines, RunnerChange};
use carrier_auth::access::ScopeRequest;
use carrier_auth::visibility::can_change_visibility;
use carrier_core::model::{Caller, Owned, Permission, Visibility};
use carrier_core::{Error, Result, Value};
use serde::Deserialize;

use super::{answer, Agents, AgentApi, Runners};
use crate::app::Services;
use crate::http::{ApiResult, App, Json, Param, Routes, User};
use crate::routes::Presenter;

/// Lost races before a change is given up.
const MAX_RACES: u32 = 50;

pub fn routes(_: &Arc<AgentApi>) -> Routes {
    Routes::default()
        .get("/acp/runners", list)
        .get("/acp/runners/{runner_id}", get)
        .user(Method::PATCH, "/acp/runners/{runner_id}", Permission::Write, update)
        .delete("/acp/runners/{runner_id}", delete)
        .post("/acp/runners/{runner_id}/agents", add_agent)
        .post("/acp/runners/{runner_id}/update", ask_to_update)
}

pub(super) async fn present(app: &Arc<Services>, runners: &Runners, caller: &Caller, runner: &Runner) -> Result<Value> {
    let presenter = Presenter::new(app, caller).await?;
    present_with(&presenter, runners, caller, runner).await
}

async fn present_with(presenter: &Presenter, runners: &Runners, caller: &Caller, runner: &Runner) -> Result<Value> {
    let mut shown = runners.machines.present(caller, runner).await?;
    if let Some(fields) = shown.as_object_mut() {
        fields.extend(presenter.ownership(runner)?);
        // Machines are shared by visibility only.
        fields.shift_remove("grants");
    }
    Ok(shown)
}

async fn list(State(app): App, axum::Extension(api): Agents, User(caller): User) -> ApiResult {
    let runners = api.runners()?;
    let presenter = Presenter::new(&app, &caller).await?;
    let mut shown = Vec::new();
    for runner in runners.machines.list(&caller).await? {
        shown.push(present_with(&presenter, runners, &caller, &runner).await?);
    }
    answer(shown)
}

async fn get(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Param(id): Param<String>,
) -> ApiResult {
    let runners = api.runners()?;
    let runner = runners.machines.get(&caller, &id).await?;
    answer(present(&app, runners, &caller, &runner).await?)
}

#[derive(Deserialize)]
struct RunnerBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    visibility: Option<Visibility>,
    #[serde(default)]
    team_id: Option<String>,
    #[serde(default)]
    agent_concurrency: Option<BTreeMap<String, Option<u32>>>,
    #[serde(default)]
    proxy_auto_update: Option<bool>,
}

/// Who may use a machine.
struct Audience {
    visibility: Visibility,
    team_id: Option<String>,
}

impl Audience {
    /// `None` when nothing would change.
    fn wanted(caller: &Caller, runner: &Runner, body: &RunnerBody) -> Result<Option<Self>> {
        let own = &runner.ownership;
        let Some(visibility) = body.visibility else { return Ok(None) };
        if visibility == own.visibility && (body.team_id.is_none() || body.team_id == own.team_id) {
            return Ok(None);
        }
        if !can_change_visibility(caller, runner.standing()) {
            return Err(Error::Forbidden("You may not change who can use this runner".into()));
        }
        Machines::refuse_managed(runner)?;
        let team_id = Machines::ownership(caller, visibility, body.team_id.as_deref())?.team_id;
        Ok(Some(Self { visibility, team_id }))
    }

    /// Store it without undoing what the machine writes at the same time.
    async fn save(self, runners: &Runners, id: &str) -> Result<()> {
        for _ in 0..MAX_RACES {
            let Some(found) = runners.stored.get_versioned(id).await? else {
                return Err(Error::NotFound(format!("Runner '{id}' not found")));
            };
            let mut runner = found.item;
            runner.ownership.visibility = self.visibility;
            runner.ownership.team_id.clone_from(&self.team_id);
            if runners.stored.replace_version(&runner, &found.version).await? {
                return Ok(());
            }
        }
        Err(Error::Conflict(format!("Runner '{id}' is changed by too many writers, try again")))
    }
}

async fn update(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<RunnerBody>,
) -> ApiResult {
    let runners = api.runners()?;
    // Both parts are checked before either is written.
    let audience = Audience::wanted(&caller, &runners.machines.get(&caller, &id).await?, &body)?;
    let change = RunnerChange {
        name: body.name,
        agent_concurrency: body.agent_concurrency,
        proxy_auto_update: body.proxy_auto_update,
    };
    let mut runner = runners.machines.change(&caller, &id, &change).await?;
    if let Some(audience) = audience {
        audience.save(runners, &id).await?;
        // Read unfiltered: a team's admin may just have hidden it from themself.
        let stored = runners.stored.get(&id).await?;
        runner = stored.ok_or_else(|| Error::NotFound(format!("Runner '{id}' not found")))?;
    }
    answer(present(&app, runners, &caller, &runner).await?)
}

async fn delete(
    axum::Extension(api): Agents,
    User(caller): User,
    Param(id): Param<String>,
) -> ApiResult<StatusCode> {
    api.runners()?.machines.revoke(&caller, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Add one agent of a machine to carrier, for whoever may use the machine.
pub(super) async fn create_agent(
    app: &Arc<Services>,
    runners: &Runners,
    caller: &Caller,
    runner: &Runner,
    acp_agent: &str,
    id: Option<&str>,
    name: Option<&str>,
) -> Result<Value> {
    let agent = runners.machines.agent_for(runner, acp_agent, id, name).await?;
    let own = &runner.ownership;
    let scope = ScopeRequest { visibility: Some(own.visibility), team_id: own.team_id.clone() };
    let saved = app.agents.create(caller, agent, &scope).await?;
    Ok(Presenter::new(app, caller).await?.whole(&saved)?.into())
}

#[derive(Deserialize)]
struct AgentOfRunner {
    acp_agent: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

async fn add_agent(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<AgentOfRunner>,
) -> ApiResult<impl IntoResponse> {
    let runners = api.runners()?;
    let runner = runners.machines.get(&caller, &id).await?;
    let filled = |text: &Option<String>| text.clone().filter(|text| !text.is_empty());
    let (agent_id, name) = (filled(&body.id), filled(&body.name));
    let made =
        create_agent(&app, runners, &caller, &runner, &body.acp_agent, agent_id.as_deref(), name.as_deref()).await?;
    Ok((StatusCode::CREATED, answer(made)?))
}

async fn ask_to_update(axum::Extension(api): Agents, User(caller): User, Param(id): Param<String>) -> ApiResult {
    answer(api.runners()?.machines.update(&caller, &id).await?)
}

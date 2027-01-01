use std::collections::BTreeMap;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use carrier_auth::access::ScopeRequest;
use carrier_config::settings::{AgentToolEnv, McpTransport, DATASOURCES_MCP};
use carrier_core::model::{AgentDefinition, Caller, Owned};
use carrier_core::{json, Error, Value};
use serde::Deserialize;

use super::agent_body::{check_helm, parse_addons, place, place_again, runtime_names, AgentBody};
use super::grants::{mark_granted, Presenter};
use super::{answer, hides_system, managed, wants_summary};
use crate::app::Services;
use crate::http::{ApiResult, App, Json, Param, Params, Routes, User, Violation};
use crate::sections::AgentSettings;

pub fn routes() -> Routes {
    Routes::default()
        .get("/agents", list)
        .post("/agents", create)
        .get("/agents/types", types)
        .get("/agents/tools", tools)
        .get("/agents/roles", roles)
        .get("/agents/mcp-integrations", mcp_integrations)
        .post("/agents/builtin/open", open_builtin)
        .get("/agents/{id}", get)
        .put("/agents/{id}", update)
        .delete("/agents/{id}", delete)
        .get("/agents/{id}/addons", addons)
        .put("/agents/{id}/addons", update_addons)
        .merge(super::grants::routes("/agents", |app| &app.agents))
}

async fn types() -> ApiResult {
    answer(json!({ "runtimes": runtime_names() }))
}

/// The roles an agent may be given, and those agents still have. Counts only
/// agents the caller sees.
async fn roles(State(app): App, User(caller): User) -> ApiResult {
    let settings = app.admin_settings.get::<AgentSettings>().await?;
    let mut counts: BTreeMap<&str, (bool, usize)> = settings.roles.iter().map(|r| (r.as_str(), (true, 0))).collect();
    let agents = app.agents.list(&caller).await?;
    for role in agents.iter().flat_map(|agent| &agent.roles) {
        counts.entry(role).or_default().1 += 1;
    }
    let row = |(name, (listed, agents))| json!({ "name": name, "listed": listed, "agents": agents });
    answer(json!({ "roles": counts.into_iter().map(row).collect::<Vec<_>>() }))
}

/// The command line tools the deployment declares. Names of variables, and
/// whether each has a value; never the value.
async fn tools(State(app): App) -> ApiResult {
    let declared = &app.settings.agents.tools;
    let wants_github = declared.values().any(|tool| tool.env.values().any(|spec| spec.github_app));
    let github = wants_github && app.targets.github_app_ready().await;
    let mut rows = Vec::new();
    for (name, tool) in declared {
        let resolved = tool.resolve_env(&*app.secrets).await?;
        let filled = |(key, spec): (&String, &AgentToolEnv)| resolved.contains_key(key) || (spec.github_app && github);
        rows.push(json!({
            "name": name,
            "label": if tool.label.is_empty() { name } else { &tool.label },
            "description": tool.description,
            "command": tool.command,
            "env_keys": tool.env.keys().collect::<Vec<_>>(),
            "configured": tool.env.iter().all(filled),
            "cli_tools": tool.cli_tools.keys().collect::<Vec<_>>(),
        }));
    }
    answer(rows)
}

/// The MCP servers an agent can be given. The data source bridge is not one:
/// its static key opens every operation of every source, while the
/// `datasource` addon grants single ones.
async fn mcp_integrations(State(app): App) -> ApiResult {
    let mut rows = Vec::new();
    for server in app.settings.mcp_integrations() {
        if server.name != DATASOURCES_MCP {
            let transport = match server.transport {
                McpTransport::StreamableHttp => "streamable_http",
                McpTransport::Sse => "sse",
                McpTransport::Stdio => "stdio",
            };
            rows.push(json!({
                "name": server.name,
                "enabled": server.enabled,
                "transport": transport,
                "configured": server.is_configured(&*app.secrets).await,
            }));
        }
    }
    answer(rows)
}

/// Agents granted to `workflow_id` that the caller cannot see otherwise, for
/// whoever sees that workflow.
async fn granted_agents(
    app: &Services,
    caller: &Caller,
    workflow_id: Option<&str>,
) -> carrier_core::Result<Vec<AgentDefinition>> {
    let Some(id) = workflow_id.filter(|id| !id.is_empty()) else { return Ok(Vec::new()) };
    if app.workflows.find(caller, id).await?.is_none() {
        return Ok(Vec::new());
    }
    app.agents.granted_to_workflow(caller, id).await
}

/// With the model in its one place, also of a definition from a repository.
fn present(presenter: &Presenter, agent: &AgentDefinition, workflow_id: Option<&str>) -> carrier_core::Result<Value> {
    let mut shown = agent.clone();
    shown.unify_model();
    let mut entry = presenter.whole(&shown)?;
    entry.insert("system".into(), agent.is_shipped().into());
    mark_granted(&mut entry, agent, workflow_id);
    Ok(entry.into())
}

async fn list(State(app): App, User(caller): User, params: Params) -> ApiResult {
    let summary = wants_summary(&params)?;
    let workflow_id = params.text("workflow_id");
    let presenter = Presenter::new(&app, &caller).await?;
    let mut agents = app.agents.list(&caller).await?;
    if hides_system(&params, &caller)? {
        agents.retain(|agent| !agent.is_shipped());
    }
    let own = agents.len();
    agents.extend(granted_agents(&app, &caller, workflow_id).await?);
    let mut entries = Vec::new();
    for (index, agent) in agents.iter().enumerate() {
        let entry =
            if summary { short(&presenter, agent, index >= own)? } else { present(&presenter, agent, workflow_id)? };
        entries.push((agent.builtin, entry));
    }
    // Carrier's own come last: people look for theirs.
    entries.sort_by_key(|(builtin, _)| *builtin);
    answer(entries.into_iter().map(|(_, entry)| entry).collect::<Vec<_>>())
}

/// Everything a list of agents draws, without prompts, Helm values and addons.
fn short(presenter: &Presenter, agent: &AgentDefinition, granted: bool) -> carrier_core::Result<Value> {
    let mut entry = super::fields(json!({
        "id": agent.id,
        "name": agent.name,
        "description": agent.description,
        "default_runtime": agent.default_runtime,
        "runner_id": agent.runner_id,
        "pool_id": agent.pool_id,
        "acp_agent": agent.acp_agent,
        "has_prompt": agent.agent_input.get("system_prompt").is_some_and(|p| p.as_str().is_some_and(|p| !p.is_empty())),
        "max_concurrency": agent.max_concurrency,
        "builtin": agent.builtin,
        "system": agent.is_shipped(),
        "source": agent.source,
    }))?;
    // As in the whole definition: only when there is something to say.
    if !agent.roles.is_empty() {
        entry.insert("roles".into(), json!(agent.roles));
    }
    if let Some(origin) = &agent.managed_by {
        entry.insert("managed_by".into(), json!(origin));
    }
    entry.extend(presenter.ownership(agent)?);
    if granted {
        entry.insert("granted_to_workflow".into(), "read".into());
    }
    Ok(entry.into())
}

async fn create(State(app): App, User(caller): User, Json(body): Json<AgentBody>) -> ApiResult<impl IntoResponse> {
    let Some(id) = body.id.clone() else {
        let loc = vec!["body".into(), "id".into()];
        return Err(Violation { kind: "missing", loc, msg: "Field required".into(), input: Value::Null }.into());
    };
    if app.agents.find(&caller, &id).await?.is_some() {
        return Err(Error::Conflict(format!("Agent '{id}' already exists")).into());
    }
    check_helm(&caller, &body, None)?;
    let place = place(&app, &caller, body.placement()?).await?;
    let blank = serde_json::from_value(json!({ "id": id })).map_err(Error::internal)?;
    let scope = body.scope();
    let agent = body.apply(&app, blank, place).await?;
    let saved = app.agents.create(&caller, agent, &scope).await?;
    let presenter = Presenter::new(&app, &caller).await?;
    Ok((StatusCode::CREATED, answer(present(&presenter, &saved, None)?)?))
}

async fn get(State(app): App, User(caller): User, Param(id): Param<String>, params: Params) -> ApiResult {
    let workflow_id = params.text("workflow_id");
    let agent = match app.agents.find(&caller, &id).await? {
        Some(agent) => Some(agent),
        None => granted_agents(&app, &caller, workflow_id).await?.into_iter().find(|agent| agent.id == id),
    };
    let agent = agent.ok_or_else(|| Error::NotFound(format!("Agent '{id}' not found")))?;
    answer(present(&Presenter::new(&app, &caller).await?, &agent, workflow_id)?)
}

/// Make the built-in agents available without an integration.
async fn open_builtin(State(app): App, User(caller): User) -> ApiResult {
    answer(json!({ "agents": app.integrations.open_builtin_agents(&caller).await? }))
}

/// Before anything of the request is looked at, so that the reason is the
/// same whatever was sent. Of some built-in agents the settings can be changed.
fn refuse_builtin(agent: &AgentDefinition) -> Result<(), Error> {
    if !agent.builtin() {
        return Ok(());
    }
    Err(Error::Forbidden(format!(
        "Agent '{}' is built into carrier and cannot be changed or deleted; create your own agent instead",
        agent.id
    )))
}

async fn update(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<AgentBody>,
) -> ApiResult {
    refuse_builtin(&app.agents.get(&caller, &id).await?)?;
    let scope = body.scope();
    let changed = |stored: AgentDefinition| {
        let (app, caller, body) = (&app, &caller, body.clone());
        async move {
            check_helm(caller, &body, Some(&stored))?;
            let place = place_again(app, caller, &stored, &body).await?;
            stored.edited(body.apply(app, stored.clone(), place).await?)
        }
    };
    let saved = managed::edit(&app.managed, &app.agents, &caller, &id, &scope, changed).await?;
    answer(present(&Presenter::new(&app, &caller).await?, &saved, None)?)
}

async fn delete(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult<StatusCode> {
    let stored = app.agents.get(&caller, &id).await?;
    refuse_builtin(&stored)?;
    if stored.builtin {
        let why = format!("Agent '{id}' is built into carrier and cannot be deleted; no workflow has to use it");
        return Err(Error::Forbidden(why).into());
    }
    managed::delete(&app.managed, &app.agents, &caller, &id).await?;
    app.targets.agent_deleted(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn addons(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult {
    answer(json!({ "addons": app.agents.get(&caller, &id).await?.addons }))
}

#[derive(Deserialize)]
struct AddonsBody {
    #[serde(default)]
    addons: Vec<Value>,
}

async fn update_addons(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<AddonsBody>,
) -> ApiResult {
    refuse_builtin(&app.agents.get(&caller, &id).await?)?;
    let addons = parse_addons(&app, body.addons).await?;
    let changed = |stored: AgentDefinition| {
        let addons = addons.clone();
        async move { Ok(AgentDefinition { addons, ..stored }) }
    };
    let scope = ScopeRequest::default();
    let saved = managed::edit(&app.managed, &app.agents, &caller, &id, &scope, changed).await?;
    answer(present(&Presenter::new(&app, &caller).await?, &saved, None)?)
}

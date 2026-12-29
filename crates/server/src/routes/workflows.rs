use std::sync::Arc;

use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use carrier_auth::access::ScopeRequest;
use carrier_auth::approvals;
use carrier_config::settings::normalize_write_prefix;
use carrier_core::model::{BrainAccess, Caller, Owned, Permission, Visibility, WorkflowDefinition};
use carrier_core::step::Step;
use carrier_core::{json, Error, Object, Value};
use carrier_workflow::definition::graph_view;
use serde::Deserialize;

use super::agent_body::limit;
use super::grants::{mark_granted, Presenter};
use super::{answer, hides_system, managed, step_label};
use crate::app::Services;
use crate::http::{ApiResult, App, Json, Param, Params, Routes, User, Violation};

pub fn routes() -> Routes {
    Routes::default()
        .get("/workflows", list)
        .post("/workflows", create)
        .get("/workflows/{id}", get)
        .put("/workflows/{id}", update)
        .delete("/workflows/{id}", delete)
        .get("/workflows/{id}/graph", graph)
        .post("/workflows/{id}/duplicate", duplicate)
        // Their own mark, not a change of the workflow.
        .user(Method::PUT, "/workflows/{id}/star", Permission::Read, star)
        .user(Method::DELETE, "/workflows/{id}/star", Permission::Read, unstar)
        .get("/step-types", step_types)
        .get("/integrations/{integration}/default-workflows", defaults)
        .post("/integrations/{integration}/default-workflows/recreate", recreate_defaults)
        .merge(super::grants::routes("/workflows", |app| &app.workflows))
}

/// Whether carrier or an integration brought it along.
pub(crate) fn is_system(workflow: &WorkflowDefinition) -> bool {
    workflow.standing().integration.is_some()
}

async fn star(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult<StatusCode> {
    app.workflows.get(&caller, &id).await?;
    app.stars.set(&caller, &id, true).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Also from one that is gone.
async fn unstar(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult<StatusCode> {
    app.stars.set(&caller, &id, false).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn steps_in_short(steps: &[Step]) -> Vec<Value> {
    let entry = |step: &Step| {
        let text = |name: &str| step.config.get(name).cloned();
        json!({
            "id": step.id,
            "type": step_label(&step.kind),
            "name": text("name").unwrap_or_else(|| step.id.clone().into()),
            "description": text("description").unwrap_or_default(),
        })
    };
    steps.iter().map(entry).collect()
}

/// `?workflow_id=` adds what is granted to that workflow: the ones it may
/// call although the caller does not see them.
async fn list(State(app): App, User(caller): User, params: Params) -> ApiResult {
    let editing = params.text("workflow_id").filter(|id| !id.is_empty());
    let mut workflows = app.workflows.list(&caller).await?;
    if hides_system(&params, &caller)? {
        workflows.retain(|workflow| !is_system(workflow));
    }
    let stars = app.stars.of(&caller).await?;
    if let Some(id) = editing.filter(|id| workflows.iter().any(|workflow| workflow.id == **id)) {
        let granted = app.workflows.granted_to_workflow(&caller, id).await?;
        workflows.extend(granted.into_iter().filter(|workflow| workflow.integration.is_none()));
    }
    let presenter = Presenter::new(&app, &caller).await?;
    let mut entries = Vec::with_capacity(workflows.len());
    for workflow in &workflows {
        let mut entry = super::fields(json!({
            "id": workflow.id,
            "name": workflow.name,
            "description": workflow.description,
            "readonly": workflow.readonly,
            "enabled": workflow.enabled,
            "integration": workflow.integration,
            "managed_by": workflow.managed_by,
            "default_key": workflow.default_key,
            "source": workflow.source,
            "steps": steps_in_short(&workflow.steps),
            "system": is_system(workflow),
            "starred": stars.contains(&workflow.id),
        }))?;
        entry.extend(presenter.ownership(workflow)?);
        if entry.get("can_share") == Some(&Value::Bool(true)) {
            entry.insert("grants".into(), json!(workflow.ownership.grants));
        }
        mark_granted(&mut entry, workflow, editing);
        entries.push(entry);
    }
    answer(entries)
}

/// A workflow as sent. PUT replaces the definition, but keeps what is in an
/// `Option` and left out, so that a client which does not know a setting
/// cannot reset it.
#[derive(Clone, Deserialize)]
struct WorkflowBody {
    /// For a new workflow only.
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    steps: Vec<Step>,
    #[serde(default)]
    on_finish: Option<Vec<Step>>,
    #[serde(default)]
    ui: Object,
    #[serde(default)]
    use_meta_llm: Option<bool>,
    #[serde(default)]
    fail_on_quota: Option<bool>,
    #[serde(default)]
    use_storage: Option<bool>,
    #[serde(default)]
    brain_access: Option<BrainAccess>,
    #[serde(default)]
    brain_write_prefixes: Option<Vec<String>>,
    /// `Some(None)`: no limit.
    #[serde(default, deserialize_with = "limit")]
    max_concurrency: Option<Option<u32>>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    approvers: Option<Vec<String>>,
    #[serde(default)]
    visibility: Option<Visibility>,
    #[serde(default)]
    team_id: Option<String>,
}

fn write_prefixes(raw: Vec<String>) -> Result<Vec<String>, Error> {
    let mut prefixes = Vec::new();
    for entry in raw.iter().filter(|entry| !entry.trim().is_empty()) {
        let prefix = normalize_write_prefix(entry).ok_or_else(|| {
            Error::Invalid(format!(
                "Invalid brain_write_prefixes entry '{entry}': needs at least two slug segments (e.g. \
                 'kb/initiatives/'), no '..', '.', empty segments or backslashes."
            ))
        })?;
        if !prefixes.contains(&prefix) {
            prefixes.push(prefix);
        }
    }
    Ok(prefixes)
}

fn clean_names(names: Vec<String>) -> Vec<String> {
    let mut clean: Vec<String> = Vec::new();
    for name in names.iter().map(|name| name.trim()).filter(|name| !name.is_empty()) {
        if !clean.iter().any(|known| known.eq_ignore_ascii_case(name)) {
            clean.push(name.to_owned());
        }
    }
    clean
}

impl WorkflowBody {
    fn scope(&self) -> ScopeRequest {
        ScopeRequest { visibility: self.visibility, team_id: self.team_id.clone() }
    }

    fn apply(self, stored: WorkflowDefinition) -> Result<WorkflowDefinition, Error> {
        let prefixes = match self.brain_write_prefixes {
            Some(raw) => write_prefixes(raw)?,
            None => stored.brain_write_prefixes,
        };
        Ok(WorkflowDefinition {
            name: self.name,
            description: self.description,
            steps: self.steps,
            on_finish: self.on_finish.unwrap_or(stored.on_finish),
            ui: self.ui,
            use_meta_llm: self.use_meta_llm.unwrap_or(stored.use_meta_llm),
            fail_on_quota: self.fail_on_quota.unwrap_or(stored.fail_on_quota),
            use_storage: self.use_storage.unwrap_or(stored.use_storage),
            brain_access: self.brain_access.unwrap_or(stored.brain_access),
            brain_write_prefixes: prefixes,
            max_concurrency: self.max_concurrency.unwrap_or(stored.max_concurrency),
            enabled: self.enabled.unwrap_or(stored.enabled),
            approvers: self.approvers.map_or(stored.approvers, clean_names),
            ..stored
        })
    }
}

/// The scope a save asks for, for checks that come before it: the integration
/// has to be active where the workflow will be.
fn asked_scope(workflow: &mut WorkflowDefinition, scope: &ScopeRequest) {
    if let Some(visibility) = scope.visibility {
        workflow.ownership.visibility = visibility;
    }
    if let Some(team) = &scope.team_id {
        workflow.ownership.team_id = Some(team.clone());
    }
}

/// Everything a definition has to pass before it is stored.
async fn prepare(
    app: &Services,
    caller: &Caller,
    workflow: &mut WorkflowDefinition,
    scope: &ScopeRequest,
    stored: Option<&WorkflowDefinition>,
) -> Result<(), Error> {
    let before = stored.map(WorkflowDefinition::all_approvers).unwrap_or_default();
    // In a workflow they make themselves it gives them nothing.
    if stored.is_some() {
        approvals::check_naming(caller, &before, &workflow.all_approvers())?;
    }
    app.definitions.prepare(caller, workflow).await?;
    asked_scope(workflow, scope);
    app.integrations.stamp(caller, workflow, stored).await
}

async fn present(app: &Arc<Services>, caller: &Caller, workflow: &WorkflowDefinition) -> ApiResult {
    answer(Presenter::new(app, caller).await?.whole(workflow)?)
}

async fn create(State(app): App, User(caller): User, Json(body): Json<WorkflowBody>) -> ApiResult<impl IntoResponse> {
    let Some(id) = body.id.clone() else {
        let loc = vec!["body".into(), "id".into()];
        return Err(Violation { kind: "missing", loc, msg: "Field required".into(), input: Value::Null }.into());
    };
    if app.workflows.find(&caller, &id).await?.is_some() {
        return Err(Error::Conflict(format!("Workflow '{id}' already exists")).into());
    }
    let blank = serde_json::from_value(json!({ "id": id })).map_err(Error::internal)?;
    let scope = body.scope();
    let mut workflow = body.apply(blank)?;
    prepare(&app, &caller, &mut workflow, &scope, None).await?;
    let saved = app.workflows.create(&caller, workflow, &scope).await?;
    app.scheduler.workflows_changed();
    Ok((StatusCode::CREATED, present(&app, &caller, &saved).await?))
}

async fn get(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult {
    present(&app, &caller, &app.workflows.get(&caller, &id).await?).await
}

async fn graph(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult {
    answer(graph_view(&app.workflows.get(&caller, &id).await?))
}

fn refuse_readonly(workflow: &WorkflowDefinition) -> Result<(), Error> {
    if workflow.readonly {
        return Err(Error::Forbidden(format!("Workflow '{}' is read-only", workflow.id)));
    }
    Ok(())
}

/// Runs in progress go on with the definition they were started with.
async fn update(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<WorkflowBody>,
) -> ApiResult {
    refuse_readonly(&app.workflows.get(&caller, &id).await?)?;
    let scope = body.scope();
    let changed = |stored: WorkflowDefinition| {
        let (app, caller, scope, body) = (&app, &caller, &scope, body.clone());
        async move {
            let mut workflow = body.apply(stored.clone())?;
            prepare(app, caller, &mut workflow, scope, Some(&stored)).await?;
            Ok(workflow)
        }
    };
    let saved = managed::edit(&app.managed, &app.workflows, &caller, &id, &scope, changed).await?;
    app.scheduler.workflows_changed();
    present(&app, &caller, &saved).await
}

async fn delete(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult<StatusCode> {
    let stored = app.workflows.get(&caller, &id).await?;
    refuse_readonly(&stored)?;
    managed::delete(&app.managed, &app.workflows, &caller, &id).await?;
    app.scheduler.workflows_changed();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Default, Deserialize)]
struct DuplicateRequest {
    /// `None`: `<name> (copy)`.
    #[serde(default)]
    name: Option<String>,
}

async fn duplicate(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    body: Option<Json<DuplicateRequest>>,
) -> ApiResult<impl IntoResponse> {
    let name = body.and_then(|Json(body)| body.name);
    let copy = app.integrations.duplicate(&caller, &id, name.as_deref()).await?;
    Ok((StatusCode::CREATED, present(&app, &caller, &copy).await?))
}

/// The step types the caller may use.
async fn step_types(State(app): App, User(caller): User) -> ApiResult {
    answer(json!({ "step_types": app.integrations.step_catalogue(&caller).await }))
}

async fn defaults(State(app): App, User(caller): User, Param(integration): Param<String>, params: Params) -> ApiResult {
    answer(app.integrations.defaults(&caller, &integration, params.text("team_id")).await?)
}

#[derive(Default, Deserialize)]
struct RecreateRequest {
    /// `None`: those of the whole deployment.
    #[serde(default)]
    team_id: Option<String>,
}

async fn recreate_defaults(
    State(app): App,
    User(caller): User,
    Param(integration): Param<String>,
    body: Option<Json<RecreateRequest>>,
) -> ApiResult {
    let team = body.and_then(|Json(body)| body.team_id);
    let result = app.integrations.recreate(&caller, &integration, team.as_deref()).await?;
    app.scheduler.workflows_changed();
    answer(result)
}

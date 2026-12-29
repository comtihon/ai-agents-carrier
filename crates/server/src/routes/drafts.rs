//! Workflows as somebody is about to change them, see [`crate::drafts`].

use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::Extension;
use carrier_core::model::{Caller, WorkflowDefinition};
use carrier_core::{json, Error, Object, Result, Value};
use serde::Deserialize;

use super::answer;
use crate::app::Services;
use crate::drafts::Draft;
use crate::http::{segment, ApiError, ApiResult, App, InProcess, Json, Param, Refused, Routes, User};

pub fn routes() -> Routes {
    Routes::default()
        .get("/drafts/workflows", list)
        .get("/drafts/workflows/{id}", get)
        .put("/drafts/workflows/{id}", save)
        // Somebody who may write may take back what they wrote.
        .user(Method::DELETE, "/drafts/workflows/{id}", carrier_core::model::Permission::Write, discard)
        .post("/drafts/workflows/{id}/publish", publish)
}

/// The live workflow of a draft. An error when the caller does not see it any
/// more: the draft shows what is in it.
async fn live(app: &Services, caller: &Caller, draft: &Draft) -> Result<Option<WorkflowDefinition>> {
    let live = app.workflows.find(caller, &draft.workflow_id).await?;
    if live.is_none() && !draft.is_new {
        return Err(Error::NotFound(format!("Workflow '{}' not found", draft.workflow_id)));
    }
    Ok(live)
}

fn in_short(draft: &Draft, live: Option<&WorkflowDefinition>) -> Value {
    json!({
        "workflow_id": draft.workflow_id,
        "name": draft.definition.get("name"),
        "is_new": draft.is_new,
        "revision": draft.revision,
        "live_changed": draft.is_outdated(live),
        "created_at": draft.created_at,
        "updated_at": draft.updated_at,
    })
}

async fn whole(app: &Services, caller: &Caller, draft: &Draft) -> ApiResult {
    let live = live(app, caller, draft).await?;
    let problems = app.definitions.problems(&draft.applied(live.as_ref())?).await;
    let mut shown = super::fields(in_short(draft, live.as_ref()))?;
    shown.insert("definition".into(), draft.definition.clone().into());
    shown.insert("notes".into(), json!(draft.notes));
    shown.insert("problems".into(), json!(problems));
    answer(shown)
}

async fn list(State(app): App, User(caller): User) -> ApiResult {
    let mut shown = Vec::new();
    for draft in app.drafts.of(&caller).await? {
        match live(&app, &caller, &draft).await {
            Ok(live) => shown.push(in_short(&draft, live.as_ref())),
            Err(Error::NotFound(_)) => {}
            Err(error) => return Err(error.into()),
        }
    }
    answer(json!({ "drafts": shown }))
}

async fn get(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult {
    whole(&app, &caller, &app.drafts.get(&caller, &id).await?).await
}

#[derive(Deserialize)]
struct Save {
    /// The fields to set.
    definition: Object,
    /// Refuse when the draft is not at this one.
    #[serde(default)]
    revision: Option<u64>,
}

async fn save(State(app): App, User(caller): User, Param(id): Param<String>, Json(body): Json<Save>) -> ApiResult {
    let live = app.workflows.find(&caller, &id).await?;
    crate::drafts::check_editable(&caller, live.as_ref())?;
    let draft = app.drafts.save(&caller, &id, &body.definition, live.as_ref(), body.revision).await?;
    whole(&app, &caller, &draft).await
}

async fn discard(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult<StatusCode> {
    app.drafts.delete(&caller, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Default, Deserialize)]
struct Publish {
    /// Also over changes others made to the live workflow.
    #[serde(default)]
    overwrite: bool,
    /// The one the user saw.
    #[serde(default)]
    revision: Option<u64>,
}

fn passed_on(refused: Refused) -> ApiError {
    ApiError::Detail(refused.status, refused.detail)
}

/// Make the draft the live workflow. Everything a save checks is checked.
async fn publish(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    Extension(inside): Extension<InProcess>,
    body: Option<Json<Publish>>,
) -> ApiResult {
    let Publish { overwrite, revision } = body.map(|Json(body)| body).unwrap_or_default();
    let draft = app.drafts.get(&caller, &id).await?;
    if revision.is_some_and(|revision| revision != draft.revision) {
        return Err(Error::Conflict("The draft has changed since you looked at it".into()).into());
    }
    let live = app.workflows.find(&caller, &id).await?;
    if draft.is_outdated(live.as_ref()) && !overwrite {
        let what = if live.is_some() { "changed" } else { "deleted" };
        let text = format!("Workflow '{id}' was {what} by somebody else since this draft was begun");
        return Err(Error::Conflict(text).into());
    }
    let prefix = &app.settings.app.api_prefix;
    let mut definition = draft.definition.clone();
    let saved = if live.is_some() {
        let path = format!("{prefix}/workflows/{}", segment(&id));
        inside.call(&caller, Method::PUT, &path, Some(&definition.into())).await
    } else {
        definition.insert("id".into(), id.clone().into());
        inside.call(&caller, Method::POST, &format!("{prefix}/workflows"), Some(&definition.into())).await
    };
    let saved = saved.map_err(passed_on)?;
    match app.drafts.delete(&caller, &id).await {
        // Somebody pressed twice.
        Ok(()) | Err(Error::NotFound(_)) => answer(saved),
        Err(error) => Err(error.into()),
    }
}

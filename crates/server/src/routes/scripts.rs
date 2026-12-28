use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use carrier_auth::access::ScopeRequest;
use carrier_core::model::Visibility;
use carrier_core::{json, Error, Value};
use carrier_steps::scripts::{slugify, ScriptDefinition};
use serde::Deserialize;

use super::grants::Presenter;
use super::{answer, wants_summary};
use crate::http::{ApiResult, App, Json, Param, Params, Routes, User};

pub fn routes() -> Routes {
    Routes::default()
        .get("/scripts", list)
        .post("/scripts", create)
        .get("/scripts/{id}", get)
        .put("/scripts/{id}", update)
        .delete("/scripts/{id}", delete)
}

#[derive(Deserialize)]
struct ScriptRequest {
    /// `None`: from the name, which makes saving by name repeatable.
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    code: String,
    /// The user has seen that there is one already.
    #[serde(default)]
    overwrite: bool,
    #[serde(default)]
    visibility: Option<Visibility>,
    #[serde(default)]
    team_id: Option<String>,
}

fn taken(name: &str) -> Error {
    Error::Conflict(format!("Script '{name}' already exists"))
}

async fn list(State(app): App, User(caller): User, params: Params) -> ApiResult {
    let summary = wants_summary(&params)?;
    let mut scripts = app.scripts.list(&caller).await?;
    let label =
        |script: &ScriptDefinition| if script.name.is_empty() { &script.id } else { &script.name }.to_lowercase();
    scripts.sort_by_cached_key(label);
    let present = Presenter::new(&app, &caller).await?;
    let entry = |script: &ScriptDefinition| -> carrier_core::Result<Value> {
        if !summary {
            return Ok(present.whole(script)?.into());
        }
        let mut entry = present.ownership(script)?;
        for (name, value) in
            [("description", json!(script.description)), ("name", json!(script.name)), ("id", json!(script.id))]
        {
            entry.shift_insert(0, name.into(), value);
        }
        Ok(entry.into())
    };
    answer(scripts.iter().map(entry).collect::<carrier_core::Result<Vec<_>>>()?)
}

async fn create(State(app): App, User(caller): User, Json(body): Json<ScriptRequest>) -> ApiResult<impl IntoResponse> {
    let id = body.id.filter(|id| !id.is_empty()).unwrap_or_else(|| slugify(&body.name));
    let existing = match app.scripts.find(&caller, &id).await? {
        Some(script) => Some(script),
        None => app.scripts.find_by_name(&caller, &body.name).await?,
    };
    if let Some(existing) = existing.as_ref().filter(|_| !body.overwrite) {
        return Err(taken(if existing.name.is_empty() { &existing.id } else { &existing.name }).into());
    }
    let script = ScriptDefinition {
        id: existing.map_or(id, |script| script.id),
        name: body.name,
        description: body.description,
        code: body.code,
        ..ScriptDefinition::default()
    };
    let scope = ScopeRequest { visibility: body.visibility, team_id: body.team_id };
    let saved = app.scripts.create(&caller, script, &scope).await?;
    Ok((StatusCode::CREATED, answer(Presenter::new(&app, &caller).await?.whole(&saved)?)?))
}

async fn get(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult {
    let script = app.scripts.get(&caller, &id).await?;
    answer(Presenter::new(&app, &caller).await?.whole(&script)?)
}

/// The id stays, whatever the name becomes.
async fn update(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<ScriptRequest>,
) -> ApiResult {
    app.scripts.get(&caller, &id).await?;
    if app.scripts.find_by_name(&caller, &body.name).await?.is_some_and(|other| other.id != id) {
        return Err(taken(&body.name).into());
    }
    let ScriptRequest { name, description, code, visibility, team_id, .. } = body;
    let changed = |stored: ScriptDefinition| {
        let script =
            ScriptDefinition { name: name.clone(), description: description.clone(), code: code.clone(), ..stored };
        std::future::ready(Ok(script))
    };
    let saved = app.scripts.edit(&caller, &id, &ScopeRequest { visibility, team_id }, changed).await?;
    answer(Presenter::new(&app, &caller).await?.whole(&saved)?)
}

async fn delete(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult<StatusCode> {
    app.scripts.delete(&caller, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use carrier_auth::access::ScopeRequest;
use carrier_core::model::{Caller, Visibility};
use carrier_core::ports::{Llm, Usage, UsageCount, UsageKey, UsageKind, UsageLog, UsageRecord};
use carrier_core::{json, Error, Object, Value};
use carrier_net::mask::masker;
use carrier_steps::scripts::{search, slugify, ScriptDefinition};
use serde::Deserialize;

use super::grants::Presenter;
use super::{answer, wants_summary};
use crate::app::Services;
use crate::http::{ApiResult, App, Json, Param, Params, Routes, User};
use crate::sections::LibrarySettings;

pub fn routes() -> Routes {
    Routes::default()
        .get("/scripts", list)
        .post("/scripts", create)
        .get("/scripts/ai-search", ai_search_status)
        .post("/scripts/ai-search", ai_search)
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

/// Without its code.
fn short(present: &Presenter, script: &ScriptDefinition) -> carrier_core::Result<Object> {
    let mut entry = present.ownership(script)?;
    for (name, value) in
        [("description", json!(script.description)), ("name", json!(script.name)), ("id", json!(script.id))]
    {
        entry.shift_insert(0, name.into(), value);
    }
    Ok(entry)
}

/// By name; with `?search=` those with all of its words, the best first.
async fn list(State(app): App, User(caller): User, params: Params) -> ApiResult {
    let summary = wants_summary(&params)?;
    let mut scripts = app.scripts.list(&caller).await?;
    let label =
        |script: &ScriptDefinition| if script.name.is_empty() { &script.id } else { &script.name }.to_lowercase();
    scripts.sort_by_cached_key(label);
    let present = Presenter::new(&app, &caller).await?;
    let entry = |(script, found): &(ScriptDefinition, Option<search::Match>)| -> carrier_core::Result<Value> {
        let mut entry = if summary { short(&present, script)? } else { present.whole(script)? };
        if let Some(found) = found {
            entry.insert("match".into(), json!(found));
        }
        Ok(entry.into())
    };
    let found = search::search(scripts, params.text("search").unwrap_or_default());
    answer(found.iter().map(entry).collect::<carrier_core::Result<Vec<_>>>()?)
}

/// The model that searches; an error that says why there is none.
async fn search_llm(app: &Services) -> Result<(Arc<dyn Llm>, Option<String>), Error> {
    let choice = app.admin_settings.get::<LibrarySettings>().await?.search_llm;
    let choice = choice.ok_or_else(|| {
        Error::Unavailable("No model is chosen for the AI search; a super admin can choose one in the settings".into())
    })?;
    choice.check(&*app.llms)?;
    Ok((app.llms.get(Some(&choice.provider))?, choice.model()))
}

/// Whether a client should offer it.
async fn ai_search_status(State(app): App) -> ApiResult {
    let reason = search_llm(&app).await.err().map(|error| error.to_string());
    answer(json!({ "available": reason.is_none(), "reason": reason }))
}

#[derive(Deserialize)]
struct Question {
    /// The conversation so far, the question last.
    messages: Vec<search::Turn>,
}

/// What a search cost the caller. It belongs to no workflow.
fn searched(caller: &Caller, used: &Usage) -> UsageRecord {
    let count = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    let subject = caller.subject();
    let key = UsageKey {
        kind: UsageKind::Llm,
        user_id: subject.map(|s| s.id.clone()).filter(|id| !id.is_empty()),
        team_id: subject.and_then(|s| Some(s.team.as_ref()?.0.clone())),
        ..UsageKey::default()
    };
    let tokens = UsageCount {
        input_tokens: count(used.input_tokens + used.cache_read_tokens + used.cache_write_tokens),
        cached_input_tokens: count(used.cache_read_tokens),
        output_tokens: count(used.output_tokens),
        ..UsageCount::once()
    };
    UsageRecord::now(key, tokens)
}

async fn ai_search(State(app): App, User(caller): User, Json(body): Json<Question>) -> ApiResult {
    let (llm, model) = search_llm(&app).await?;
    let scripts = app.scripts.list(&caller).await?;
    let found = search::ask(&*llm, model, scripts, &body.messages).await?;
    app.usage.record(searched(&caller, &found.usage)).await;
    let present = Presenter::new(&app, &caller).await?;
    let mut rows = Vec::with_capacity(found.scripts.len());
    for (script, why) in &found.scripts {
        let mut row = short(&present, script)?;
        row.insert("why".into(), masker().mask_text(why).into());
        rows.push(row);
    }
    answer(json!({ "answer": masker().mask_text(&found.answer), "scripts": rows }))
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

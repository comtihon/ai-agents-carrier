//! The list of conversations, and what the chat was used for.

use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::Extension;
use carrier_auth::visibility::require_super_admin;
use carrier_core::model::Permission;
use carrier_core::ports::{ChatMessage, ChatRole};
use carrier_core::{json, Error, Object, Result, Value};
use serde::Deserialize;

use super::allowed::{choices, Allowed};
use super::heads::{title_of, Head};
use super::tools::{Purpose, Tools};
use super::work;
use super::Chat;
use crate::http::{ApiResult, App, InProcess, Json, Param, Routes, User};
use crate::plugins::management::{Ctx, Surface};
use crate::sections::ChatSettings;

pub(super) fn routes() -> Routes {
    Routes::default()
        .get("/chat/threads", threads)
        .post("/chat/threads", begin)
        .get("/chat/threads/{id}", thread)
        .put("/chat/threads/{id}", rename)
        .user(Method::DELETE, "/chat/threads/{id}", Permission::Write, delete)
        .get("/chat/usage", own_usage)
        .get("/chat/usage/all", usage)
        .get("/chat/tools", tools)
}

async fn threads(User(caller): User, Extension(chat): Extension<Chat>) -> ApiResult {
    let heads = chat.heads.of(&caller).await?;
    Ok(axum::Json(json!({ "threads": heads.iter().map(Head::view).collect::<Vec<_>>() })))
}

#[derive(Default, Deserialize)]
struct Title {
    #[serde(default)]
    title: String,
}

/// One nobody has said anything in yet.
async fn begin(
    User(caller): User,
    Extension(chat): Extension<Chat>,
    body: Option<Json<Title>>,
) -> ApiResult<(StatusCode, axum::Json<Value>)> {
    let title = body.map(|Json(body)| title_of(&body.title)).unwrap_or_default();
    let thread = chat.threads.open_or_begin(&caller, &uuid::Uuid::new_v4().to_string()).await?;
    let head = Head::new(&thread.id, &caller, title);
    chat.heads.0.insert(&head).await?;
    Ok((StatusCode::CREATED, axum::Json(head.view())))
}

/// What people see of a conversation: neither results of tools nor empty
/// messages.
fn shown(messages: &[ChatMessage]) -> Vec<Value> {
    let said = messages.iter().filter(|m| matches!(m.role, ChatRole::User | ChatRole::Assistant));
    let entry = |m: &ChatMessage| {
        let tools: Vec<&str> = m.tool_calls.iter().map(|call| call.name.as_str()).collect();
        json!({ "role": m.role, "content": m.content, "tools": tools })
    };
    said.filter(|m| !m.content.is_empty() || !m.tool_calls.is_empty()).map(entry).collect()
}

async fn thread(User(caller): User, Extension(chat): Extension<Chat>, Param(id): Param<String>) -> ApiResult {
    let head = chat.heads.get(&caller, &id).await?;
    let thread = chat.threads.open(&caller, &id).await?;
    let mut view = head.view();
    view["messages"] = json!(shown(&thread.messages));
    view["questions"] = json!(thread.questions());
    Ok(axum::Json(view))
}

async fn rename(
    User(caller): User,
    Extension(chat): Extension<Chat>,
    Param(id): Param<String>,
    Json(body): Json<Title>,
) -> ApiResult {
    Ok(axum::Json(chat.heads.rename(&caller, &id, &body.title).await?.view()))
}

async fn delete(
    User(caller): User,
    Extension(chat): Extension<Chat>,
    Param(id): Param<String>,
) -> ApiResult<StatusCode> {
    chat.heads.get(&caller, &id).await?;
    chat.threads.0.delete(&id).await?;
    chat.heads.0.delete(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Where the caller and their team stand.
async fn own_usage(State(app): App, User(caller): User, Extension(chat): Extension<Chat>) -> ApiResult {
    let settings = app.admin_settings.get::<ChatSettings>().await?;
    let standings = chat.meter.standings(&settings, caller.subject()).await?;
    let blocked = standings.iter().any(|standing| standing.is_blocked());
    Ok(axum::Json(json!({ "blocked": blocked, "usage": standings })))
}

/// Everybody's, with names.
async fn usage(State(app): App, User(caller): User, Extension(chat): Extension<Chat>) -> ApiResult {
    require_super_admin(&caller, "see what everybody uses the chat for")?;
    let settings = app.admin_settings.get::<ChatSettings>().await?;
    let standings = chat.meter.all(&settings).await?;
    let teams = app.directory.team_names().await?;
    let mut shown = Vec::with_capacity(standings.len());
    for standing in standings {
        let name = match standing.scope {
            super::meter::Kind::Team => teams.get(&standing.id).cloned(),
            super::meter::Kind::User => {
                app.directory.user(&standing.id).await?.and_then(|user| user.name.or(user.email))
            }
        };
        let mut entry = json!(standing);
        entry["name"] = json!(name);
        shown.push(entry);
    }
    Ok(axum::Json(json!({ "usage": shown })))
}

/// What can be allowed, for the settings.
async fn tools(
    State(app): App,
    User(caller): User,
    Extension(chat): Extension<Chat>,
    Extension(inside): Extension<InProcess>,
) -> ApiResult {
    require_super_admin(&caller, "choose the tools of the chat")?;
    let agents = chat.links.agents.get();
    let programs = agents.map(|a| a.executor.agents.provisions.registry.tools.keys().cloned().collect::<Vec<_>>());
    let ctx = Ctx {
        app: std::sync::Arc::clone(&app),
        inside,
        links: std::sync::Arc::clone(&chat.links),
        caller,
        surface: Surface::Chat,
    };
    let tools = Tools { toolbox: chat.toolbox, ctx, allowed: Allowed::default(), purpose: Purpose::Page };
    let mut specs = tools.specs().await?;
    specs.extend(work::specs());
    let groups = choices(&specs, &*app.mcp, programs.unwrap_or_default().into_iter());
    Ok(axum::Json(json!({ "groups": groups })))
}

/// What people told an older carrier becomes part of the list; see
/// [`super::heads`].
pub(super) async fn list_old(chat: &Chat, marks: &dyn carrier_core::ports::KeyValueStore) -> Result<()> {
    const DONE: (&str, &str) = ("upgrades", "chat_thread_heads");
    if marks.get(DONE.0, DONE.1).await?.is_some() {
        return Ok(());
    }
    let mut listed = 0;
    let threads = chat.threads.0.find(Object::new()).await?;
    for thread in threads.iter().filter(|thread| !thread.is_of_session()) {
        match chat.heads.0.insert(&thread.head()).await {
            Ok(()) => listed += 1,
            Err(Error::Conflict(_)) => {}
            Err(error) => return Err(error),
        }
    }
    tracing::info!(listed, "conversations of an older carrier are in the list now");
    marks.set(DONE.0, DONE.1, json!({ "changed": listed }), None).await
}

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use carrier_chat::{
    owner_of, AgentOffer, Answer, Cursor, Entry, Event, NewChat, OpId, Page, Scope, Seen, SessionChange, SessionView,
    Snapshot, Watch,
};
use carrier_core::model::{Caller, Permission, Visibility};
use carrier_core::{json, Error, Result, Value};
use futures::{Stream, StreamExt};
use serde::Deserialize;

use super::Service;
use crate::app::Services;
use crate::http::{ApiResult, App, Json, Param, Params, Routes, User};

/// Of a request; the chat itself is stricter with each text.
const MAX_BODY: usize = 1 << 20;
/// Proxies close a connection that is silent, and clients give up on one.
const PING_EVERY: Duration = Duration::from_secs(15);
/// Then the client connects again, and is asked again who it is.
const MAX_STREAM: Duration = Duration::from_secs(15 * 60);
const MAX_PAGE: u64 = 100;

/// What both kinds of session can do.
const SHARED: [&str; 2] = ["interrupt", "queue"];
/// What sessions with the assistant have besides.
const ASSISTANT: &[&str] = &["assistant", "questions", "drafts", "work"];
/// What there is where people sign in.
const PEOPLE: [&str; 2] = ["notes", "authors"];
/// What sessions with an agent on a machine have besides.
const MACHINES: &[&str] = &["agents", "permissions", "model"];

/// Who may read and write is what it is everywhere. A session on a machine
/// takes more, which its backend checks.
pub fn routes() -> Routes {
    let (read, write) = (Permission::Read, Permission::Write);
    Routes::default()
        .user(Method::GET, "/chat2/capabilities", read, capabilities)
        .user(Method::GET, "/chat2/agents", read, agents)
        .user(Method::GET, "/chat2/sessions", read, list)
        .user_with_limit(Method::POST, "/chat2/sessions", write, MAX_BODY, create)
        .user(Method::GET, "/chat2/sessions/{id}", read, show)
        .user_with_limit(Method::PATCH, "/chat2/sessions/{id}", write, MAX_BODY, change)
        .user(Method::DELETE, "/chat2/sessions/{id}", write, close)
        .user(Method::GET, "/chat2/sessions/{id}/entries", read, entries)
        .user(Method::GET, "/chat2/sessions/{id}/entries/{entry}/output", read, output)
        .user(Method::GET, "/chat2/sessions/{id}/events", read, events)
        .user_with_limit(Method::POST, "/chat2/sessions/{id}/messages", write, MAX_BODY, send)
        .user_with_limit(Method::POST, "/chat2/sessions/{id}/interrupt", write, MAX_BODY, interrupt)
        .user_with_limit(Method::POST, "/chat2/sessions/{id}/answers", write, MAX_BODY, answer)
        .user_with_limit(Method::POST, "/chat2/sessions/{id}/seen", write, MAX_BODY, seen)
}

/// A request with the id its client made for it.
#[derive(Deserialize)]
struct Operation<T> {
    op_id: String,
    #[serde(flatten)]
    body: T,
}

#[derive(Deserialize)]
struct Nothing {}

#[derive(Deserialize)]
struct Message {
    text: String,
    #[serde(default)]
    mode: Mode,
    /// For the other people only. `mode` does not count then.
    #[serde(default)]
    note: bool,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    /// After the messages that wait already.
    #[default]
    Queue,
    /// Instead of the turn that is going on.
    Now,
}

#[derive(Deserialize)]
struct Answered {
    /// The permission or question.
    entry: String,
    #[serde(flatten)]
    answer: Answer,
}

type Chats = Extension<Service>;

/// What works for the caller. Anything a client does not find here does not
/// exist.
async fn capabilities(State(app): App, User(caller): User, Extension(service): Chats) -> ApiResult<axum::Json<Value>> {
    let user = match &caller {
        Caller::User { subject, .. } => Some(&subject.id),
        Caller::System | Caller::ApiKey { .. } => None,
    };
    let may_chat = service.chats.is_some() && owner_of(&caller).is_ok();
    let parts = [
        (may_chat && caller.has(Permission::Write), ASSISTANT),
        (may_chat && service.has_machines && caller.has(Permission::ChatSessions), MACHINES),
    ];
    let mut features: Vec<&str> =
        parts.into_iter().filter(|(is_on, _)| *is_on).flat_map(|(_, names)| names).copied().collect();
    let mut visibility = vec![Visibility::Private];
    let mut teams = Vec::new();
    if let Some((team, _)) = caller.subject().and_then(|subject| subject.team.as_ref()) {
        teams.extend(app.directory.team(team).await?.map(|team| json!({ "id": team.id, "name": team.name })));
    }
    if !features.is_empty() {
        features.extend(SHARED);
        if user.is_some() {
            features.extend(PEOPLE);
            visibility.extend((!teams.is_empty()).then_some(Visibility::Team));
            visibility.push(Visibility::Public);
        }
    }
    Ok(axum::Json(json!({ "user_id": user, "features": features, "visibility": visibility, "teams": teams })))
}

async fn agents(User(caller): User, Extension(service): Chats) -> ApiResult<axum::Json<Vec<AgentOffer>>> {
    Ok(axum::Json(service.get()?.agents(&caller).await?))
}

/// Leave out the drafts that are published or discarded: only carrier knows.
async fn drop_old_drafts(app: &Services, caller: &Caller, views: &mut [&mut SessionView]) -> Result<()> {
    if views.iter().all(|view| view.session.drafts.is_empty()) {
        return Ok(());
    }
    let drafts = app.drafts.of(caller).await?;
    for view in views {
        view.session.drafts.retain(|id| drafts.iter().any(|draft| draft.workflow_id == *id));
    }
    Ok(())
}

async fn list(
    State(app): App,
    User(caller): User,
    Extension(service): Chats,
    params: Params,
) -> ApiResult<axum::Json<Vec<SessionView>>> {
    let scope = match params.text("scope") {
        None => Scope::All,
        Some("mine") => Scope::Mine,
        Some("shared") => Scope::Shared,
        Some(_) => return Err(Error::Invalid("scope must be 'mine' or 'shared'".into()).into()),
    };
    let mut views = service.get()?.list(&caller, scope).await?;
    drop_old_drafts(&app, &caller, &mut views.iter_mut().collect::<Vec<_>>()).await?;
    Ok(axum::Json(views))
}

async fn create(
    User(caller): User,
    Extension(service): Chats,
    Json(new): Json<Operation<NewChat>>,
) -> ApiResult<(StatusCode, axum::Json<Snapshot>)> {
    let op = OpId::parse(&new.op_id)?;
    let made = service.get()?.create(&caller, &op, new.body).await?;
    Ok((StatusCode::CREATED, axum::Json(made)))
}

async fn show(
    State(app): App,
    User(caller): User,
    Extension(service): Chats,
    Param(id): Param<String>,
) -> ApiResult<axum::Json<Snapshot>> {
    let mut shown = service.get()?.get(&caller, &id).await?;
    drop_old_drafts(&app, &caller, &mut [&mut shown.session]).await?;
    Ok(axum::Json(shown))
}

async fn change(
    State(app): App,
    User(caller): User,
    Extension(service): Chats,
    Param(id): Param<String>,
    Json(change): Json<SessionChange>,
) -> ApiResult<axum::Json<SessionView>> {
    let mut changed = service.get()?.change(&caller, &id, change).await?;
    drop_old_drafts(&app, &caller, &mut [&mut changed]).await?;
    Ok(axum::Json(changed))
}

async fn close(User(caller): User, Extension(service): Chats, Param(id): Param<String>) -> ApiResult<StatusCode> {
    service.get()?.close(&caller, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn entries(
    User(caller): User,
    Extension(service): Chats,
    Param(id): Param<String>,
    params: Params,
) -> ApiResult<axum::Json<Vec<Entry>>> {
    let limit = params.number("limit", MAX_PAGE, 1..=MAX_PAGE)?;
    let page = match params.text("after") {
        Some(_) => Page::After(params.number("after", 0, 0..=u64::MAX)?),
        None => Page::Before(params.number("before", u64::MAX, 0..=u64::MAX)?),
    };
    let limit = usize::try_from(limit).unwrap_or(1);
    Ok(axum::Json(service.get()?.entries(&caller, &id, page, limit).await?))
}

async fn output(
    User(caller): User,
    Extension(service): Chats,
    Param((id, entry)): Param<(String, String)>,
) -> ApiResult<String> {
    Ok(service.get()?.output(&caller, &id, &entry).await?)
}

async fn send(
    User(caller): User,
    Extension(service): Chats,
    Param(id): Param<String>,
    Json(Operation { op_id, body }): Json<Operation<Message>>,
) -> ApiResult<axum::Json<Entry>> {
    let now = matches!(body.mode, Mode::Now);
    let op = OpId::parse(&op_id)?;
    let chats = service.get()?;
    if body.note {
        return Ok(axum::Json(chats.note(&caller, &id, &op, body.text).await?));
    }
    Ok(axum::Json(chats.send(&caller, &id, &op, body.text, now).await?))
}

async fn interrupt(
    User(caller): User,
    Extension(service): Chats,
    Param(id): Param<String>,
    Json(Operation { op_id, .. }): Json<Operation<Nothing>>,
) -> ApiResult<StatusCode> {
    service.get()?.interrupt(&caller, &id, &OpId::parse(&op_id)?).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn answer(
    User(caller): User,
    Extension(service): Chats,
    Param(id): Param<String>,
    Json(Operation { op_id, body }): Json<Operation<Answered>>,
) -> ApiResult<axum::Json<Entry>> {
    let op = OpId::parse(&op_id)?;
    Ok(axum::Json(service.get()?.answer(&caller, &id, &op, &body.entry, body.answer).await?))
}

async fn seen(
    User(caller): User,
    Extension(service): Chats,
    Param(id): Param<String>,
    Json(Operation { op_id, body }): Json<Operation<Seen>>,
) -> ApiResult<StatusCode> {
    service.get()?.seen(&caller, &id, &OpId::parse(&op_id)?, body).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Server-sent events: the live changes after `cursor`.
async fn events(
    State(app): App,
    User(caller): User,
    Extension(service): Chats,
    Param(id): Param<String>,
    params: Params,
) -> ApiResult<Response> {
    let cursor: Cursor = params.required("cursor")?.parse()?;
    let watch = service.get()?.watch(&caller, &id, cursor).await?;
    let headers = [
        (header::CONTENT_TYPE, "text/event-stream; charset=utf-8"),
        (header::CACHE_CONTROL, "no-cache"),
        (header::HeaderName::from_static("x-accel-buffering"), "no"),
    ];
    let lines = lines(watch, app, caller).take_until(tokio::time::sleep(MAX_STREAM)).map(Ok::<_, Infallible>);
    Ok((headers, Body::from_stream(lines)).into_response())
}

fn lines(watch: Watch, app: Arc<Services>, caller: Caller) -> impl Stream<Item = String> + Send {
    futures::stream::unfold((watch, app, caller), |(mut watch, app, caller)| async move {
        let text = match tokio::time::timeout(PING_EVERY, watch.next()).await {
            Err(_) => ": ping\n\n".to_owned(),
            Ok(Ok(changes)) => {
                let mut lines = String::new();
                for (cursor, event) in &changes {
                    let event = shown(&app, &caller, event).await;
                    lines.push_str(&format!("id: {cursor}\ndata: {event}\n\n"));
                }
                lines
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "a chat session cannot be followed any more");
                return None;
            }
        };
        Some((text, (watch, app, caller)))
    })
}

async fn shown(app: &Services, caller: &Caller, event: &Event) -> Value {
    let Event::Session(view) = event else { return json!(event) };
    let mut view = view.clone();
    if let Err(error) = drop_old_drafts(app, caller, &mut [&mut view]).await {
        tracing::warn!(%error, "a chat session is shown with drafts that may be gone");
    }
    json!(Event::Session(view))
}

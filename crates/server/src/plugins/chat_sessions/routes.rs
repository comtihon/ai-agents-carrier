use std::convert::Infallible;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use carrier_chat::{
    AgentOffer, Answer, Cursor, Entry, NewChat, OpId, Page, Seen, SessionChange, SessionView, Snapshot, Watch,
};
use carrier_core::model::{Caller, Permission};
use carrier_core::{json, Value};
use futures::{Stream, StreamExt};
use serde::Deserialize;

use super::Service;
use crate::http::{ApiResult, Json, Param, Params, Routes, User};

/// Of a request; the chat itself is stricter with each text.
const MAX_BODY: usize = 1 << 20;
/// Proxies close a connection that is silent, and clients give up on one.
const PING_EVERY: Duration = Duration::from_secs(15);
/// Then the client connects again, and is asked again who it is.
const MAX_STREAM: Duration = Duration::from_secs(15 * 60);
const MAX_PAGE: u64 = 100;

/// What works. Anything a client does not find here does not exist.
const FEATURES: [&str; 4] = ["permissions", "interrupt", "queue", "model"];

pub fn routes() -> Routes {
    let who = Permission::ChatSessions;
    Routes::default()
        .user(Method::GET, "/chat2/capabilities", who, capabilities)
        .user(Method::GET, "/chat2/agents", who, agents)
        .user(Method::GET, "/chat2/sessions", who, list)
        .user_with_limit(Method::POST, "/chat2/sessions", who, MAX_BODY, create)
        .user(Method::GET, "/chat2/sessions/{id}", who, show)
        .user_with_limit(Method::PATCH, "/chat2/sessions/{id}", who, MAX_BODY, change)
        .user(Method::DELETE, "/chat2/sessions/{id}", who, close)
        .user(Method::GET, "/chat2/sessions/{id}/entries", who, entries)
        .user(Method::GET, "/chat2/sessions/{id}/entries/{entry}/output", who, output)
        .user(Method::GET, "/chat2/sessions/{id}/events", who, events)
        .user_with_limit(Method::POST, "/chat2/sessions/{id}/messages", who, MAX_BODY, send)
        .user_with_limit(Method::POST, "/chat2/sessions/{id}/interrupt", who, MAX_BODY, interrupt)
        .user_with_limit(Method::POST, "/chat2/sessions/{id}/answers", who, MAX_BODY, answer)
        .user_with_limit(Method::POST, "/chat2/sessions/{id}/seen", who, MAX_BODY, seen)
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

async fn capabilities(User(caller): User, Extension(service): Chats) -> axum::Json<Value> {
    let user = match &caller {
        Caller::User { subject, .. } => Some(&subject.id),
        Caller::System | Caller::ApiKey { .. } => None,
    };
    let features: &[&str] = if service.0.is_some() { &FEATURES } else { &[] };
    axum::Json(json!({ "user_id": user, "features": features }))
}

async fn agents(User(caller): User, Extension(service): Chats) -> ApiResult<axum::Json<Vec<AgentOffer>>> {
    Ok(axum::Json(service.get()?.agents(&caller).await?))
}

async fn list(User(caller): User, Extension(service): Chats) -> ApiResult<axum::Json<Vec<SessionView>>> {
    Ok(axum::Json(service.get()?.list(&caller).await?))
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
    User(caller): User,
    Extension(service): Chats,
    Param(id): Param<String>,
) -> ApiResult<axum::Json<Snapshot>> {
    Ok(axum::Json(service.get()?.get(&caller, &id).await?))
}

async fn change(
    User(caller): User,
    Extension(service): Chats,
    Param(id): Param<String>,
    Json(change): Json<SessionChange>,
) -> ApiResult<axum::Json<SessionView>> {
    Ok(axum::Json(service.get()?.change(&caller, &id, change).await?))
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
    Ok(axum::Json(service.get()?.send(&caller, &id, &op, body.text, now).await?))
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
    let lines = lines(watch).take_until(tokio::time::sleep(MAX_STREAM)).map(Ok::<_, Infallible>);
    Ok((headers, Body::from_stream(lines)).into_response())
}

fn lines(watch: Watch) -> impl Stream<Item = String> + Send {
    futures::stream::unfold(watch, |mut watch| async move {
        let text = match tokio::time::timeout(PING_EVERY, watch.next()).await {
            Err(_) => ": ping\n\n".to_owned(),
            Ok(Ok(changes)) => {
                let lines = changes.iter().map(|(cursor, event)| format!("id: {cursor}\ndata: {}\n\n", json!(**event)));
                lines.collect()
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "a chat session cannot be followed any more");
                return None;
            }
        };
        Some((text, watch))
    })
}

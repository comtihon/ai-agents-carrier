//! The assistant of the web UI: `/chat`, and `/copilotkit` for clients of
//! that SDK.
//!
//! It has the management tools, run as the person who chats.

mod allowed;
pub(super) mod assistant;
pub(super) mod authors;
mod copilotkit;
mod engine;
mod heads;
mod meter;
mod routes;
mod stream;
mod thread;
mod tools;
mod turn;
mod work;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use carrier_core::ports::KeyValueStore;
use carrier_core::Result;
use futures::{FutureExt, Stream, StreamExt};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use self::allowed::Allowed;
use self::heads::Heads;
use self::meter::Meter;
use self::stream::{Client, Events, Input, Streamed};
use self::thread::Threads;
use self::tools::{Purpose, Tools};
use self::turn::Turn;
use super::management::{Ctx, Surface, Toolbox};
use super::python_json::dumps;
use super::Links;
use crate::app::{Background, Base, Extensions, Plugin};
use crate::http::{ApiResult, App, InProcess, Json, Routes, User};
use crate::sections::ChatSettings;

/// Serves the chat with the tools of `toolbox`.
pub struct ChatPlugin {
    toolbox: Arc<Toolbox>,
    links: Arc<Links>,
}

impl ChatPlugin {
    pub fn new(toolbox: Arc<Toolbox>, links: Arc<Links>) -> Self {
        Self { toolbox, links }
    }
}

pub(super) const SWITCHED_OFF: &str = "the chat is switched off (CHAT_ENABLED)";

/// Seconds of silence a connection is trusted with.
const SILENCE: Duration = Duration::from_secs(15);

/// What the handlers need besides the services.
#[derive(Clone)]
struct Chat {
    toolbox: Arc<Toolbox>,
    links: Arc<Links>,
    threads: Threads,
    heads: Heads,
    meter: Meter,
}

#[async_trait]
impl Plugin for ChatPlugin {
    async fn extend(&self, base: &Base) -> Result<Extensions> {
        let chat = Chat {
            toolbox: Arc::clone(&self.toolbox),
            links: Arc::clone(&self.links),
            threads: Threads(base.store.repository()),
            heads: Heads(base.store.repository()),
            meter: Meter::new(base.store.repository(), Arc::clone(&base.usage)),
        };
        let routes = Routes::default()
            .post("/chat", say)
            .post("/chat/resume", resume)
            .merge(routes::routes())
            .under(&base.settings.app.api_prefix)
            .provide(chat.clone())
            .merge(copilotkit::routes());
        if !base.settings.chat.enabled {
            return Ok(Extensions { routes: routes.switched_off(SWITCHED_OFF), ..Extensions::default() });
        }
        let old = OldThreads { chat, marks: base.store.key_values() };
        Ok(Extensions { routes, background: vec![Arc::new(old)], ..Extensions::default() })
    }
}

/// Puts the conversations of an older carrier into the list, once.
struct OldThreads {
    chat: Chat,
    marks: Arc<dyn KeyValueStore>,
}

#[async_trait]
impl Background for OldThreads {
    async fn run(&self, _: CancellationToken) {
        if let Err(error) = routes::list_old(&self.chat, &*self.marks).await {
            tracing::error!(%error, "older conversations are not in the list; it is tried again at the next start");
        }
    }
}

#[derive(Deserialize)]
struct Say {
    message: String,
    #[serde(default)]
    thread_id: Option<String>,
}

#[derive(Deserialize)]
struct Resume {
    thread_id: String,
    /// By the number of the question.
    answers: BTreeMap<String, String>,
}

async fn say(
    State(app): App,
    User(caller): User,
    Extension(chat): Extension<Chat>,
    Extension(inside): Extension<InProcess>,
    Json(body): Json<Say>,
) -> ApiResult<Response> {
    let thread = body.thread_id.filter(|id| !id.is_empty()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let ctx = Ctx { app, inside, links: Arc::clone(&chat.links), caller, surface: Surface::Chat };
    stream(chat, ctx, thread, Input::Message(body.message)).await
}

async fn resume(
    State(app): App,
    User(caller): User,
    Extension(chat): Extension<Chat>,
    Extension(inside): Extension<InProcess>,
    Json(body): Json<Resume>,
) -> ApiResult<Response> {
    let ctx = Ctx { app, inside, links: Arc::clone(&chat.links), caller, surface: Surface::Chat };
    stream(chat, ctx, body.thread_id, Input::Answers(body.answers)).await
}

/// Server-sent events, one JSON object each. The turn runs inside the body:
/// a client that goes away ends it.
async fn stream(chat: Chat, ctx: Ctx, thread: String, input: Input) -> ApiResult<Response> {
    let settings = ctx.app.admin_settings.get::<ChatSettings>().await?;
    let allowed = Allowed::new(settings.tools_for(ctx.caller.subject()));
    let (sender, events) = futures::channel::mpsc::unbounded();
    let turn = Turn {
        threads: chat.threads,
        meter: chat.meter,
        settings,
        tools: Tools { toolbox: chat.toolbox, ctx, allowed, purpose: Purpose::Page },
        listener: Client { heads: chat.heads, events: Events(sender) },
    };
    let work = Streamed(turn).run(thread, input).into_stream().filter_map(|()| std::future::ready(None));
    let events = futures::stream::select(events, work.boxed());
    let lines = events.map(|event| format!("data: {}\n\n", dumps(&event)));
    let lines = kept_alive(lines).map(Ok::<_, std::convert::Infallible>);
    let headers = [
        (header::CONTENT_TYPE, "text/event-stream; charset=utf-8"),
        (header::CACHE_CONTROL, "no-cache"),
        (header::HeaderName::from_static("x-accel-buffering"), "no"),
    ];
    Ok((headers, Body::from_stream(lines)).into_response())
}

/// `lines` with a comment, which clients skip, whenever nothing was said for a
/// while: proxies close a connection that is silent, and an agent can work
/// for minutes.
fn kept_alive(lines: impl Stream<Item = String> + Send + 'static) -> impl Stream<Item = String> + Send {
    futures::stream::unfold(lines.boxed(), |mut lines| async move {
        let next = tokio::time::timeout(SILENCE, lines.next()).await;
        let line = next.unwrap_or_else(|_| Some(": working\n\n".into()))?;
        Some((line, lines))
    })
}

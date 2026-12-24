//! The assistant of the web UI: `/chat`, and `/copilotkit` for clients of
//! that SDK.
//!
//! It has the management tools, run as the person who chats.

mod copilotkit;
mod thread;
mod tools;
mod turn;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use carrier_core::Result;
use futures::{FutureExt, StreamExt};
use serde::Deserialize;

use self::thread::Threads;
use self::tools::Tools;
use self::turn::{Events, Input, Turn};
use super::management::{Ctx, Surface, Toolbox};
use super::python_json::dumps;
use super::Links;
use crate::app::{Base, Extensions, Plugin};
use crate::http::{App, InProcess, Json, Routes, User};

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

/// What the handlers need besides the services.
#[derive(Clone)]
struct Chat {
    toolbox: Arc<Toolbox>,
    links: Arc<Links>,
    threads: Threads,
}

#[async_trait]
impl Plugin for ChatPlugin {
    async fn extend(&self, base: &Base) -> Result<Extensions> {
        let chat = Chat {
            toolbox: Arc::clone(&self.toolbox),
            links: Arc::clone(&self.links),
            threads: Threads(base.store.repository()),
        };
        let routes = Routes::default()
            .post("/chat", say)
            .post("/chat/resume", resume)
            .under(&base.settings.app.api_prefix)
            .provide(chat)
            .merge(copilotkit::routes());
        Ok(Extensions { routes, ..Extensions::default() })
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
) -> Response {
    let thread = body.thread_id.filter(|id| !id.is_empty()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let ctx = Ctx { app, inside, links: Arc::clone(&chat.links), caller, surface: Surface::Chat };
    stream(chat, ctx, thread, Input::Message(body.message))
}

async fn resume(
    State(app): App,
    User(caller): User,
    Extension(chat): Extension<Chat>,
    Extension(inside): Extension<InProcess>,
    Json(body): Json<Resume>,
) -> Response {
    let ctx = Ctx { app, inside, links: Arc::clone(&chat.links), caller, surface: Surface::Chat };
    stream(chat, ctx, body.thread_id, Input::Answers(body.answers))
}

/// Server-sent events, one JSON object each. The turn runs inside the body:
/// a client that goes away ends it.
fn stream(chat: Chat, ctx: Ctx, thread: String, input: Input) -> Response {
    let (sender, events) = futures::channel::mpsc::unbounded();
    let turn = Turn {
        threads: chat.threads,
        tools: Tools { toolbox: chat.toolbox, ctx },
        events: Events(sender),
    };
    let work = turn.run(thread, input).into_stream().filter_map(|()| std::future::ready(None));
    let events = futures::stream::select(events, work.boxed());
    let lines = events.map(|event| Ok::<_, std::convert::Infallible>(format!("data: {}\n\n", dumps(&event))));
    let headers = [
        (header::CONTENT_TYPE, "text/event-stream; charset=utf-8"),
        (header::CACHE_CONTROL, "no-cache"),
        (header::HeaderName::from_static("x-accel-buffering"), "no"),
    ];
    (headers, Body::from_stream(lines)).into_response()
}

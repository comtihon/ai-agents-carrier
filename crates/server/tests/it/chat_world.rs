//! Carrier with the assistant in `/chat2`, a model that follows a script and one
//! tool, to be restarted at will.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, BodyDataStream};
use carrier_core::ports::{McpTools, ToolSpec};
use carrier_core::{json, Object, Result, Value};
use carrier_server::app::{Base, Extensions, Plugin, Running};
use carrier_store::Store;
use futures::StreamExt;
use tower::ServiceExt;

use crate::access::{Guarded, ADMINS_WRITE};
use crate::chat::{plugins, Script, CHAT_ON};
use crate::chat_work::Crew;

pub const SESSIONS: &str = "/api/v1/chat2/sessions";

/// An MCP server with one tool, which never comes back unless it is quick. It
/// keeps what it was called with.
#[derive(Clone, Default)]
pub struct Slow {
    is_quick: bool,
    called: Arc<Mutex<Vec<Object>>>,
}

impl Slow {
    pub fn calls(&self) -> Vec<Object> {
        self.called.lock().unwrap().clone()
    }
}

#[async_trait]
impl McpTools for Slow {
    async fn list(&self) -> Result<Vec<ToolSpec>> {
        Ok(vec![ToolSpec { name: "deploy".into(), description: "Deploys.".into(), input_schema: json!({}) }])
    }

    /// With `panics` it does, with that text.
    async fn call(&self, _: &str, arguments: Object) -> Result<Value> {
        self.called.lock().unwrap().push(arguments.clone());
        if let Some(why) = arguments.get("panics").and_then(Value::as_str) {
            panic!("{why}");
        }
        if self.is_quick {
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            return Ok(json!({ "content": [{ "type": "text", "text": "Deployed" }] }));
        }
        std::future::pending().await
    }
}

#[async_trait]
impl Plugin for Slow {
    async fn extend(&self, _: &Base) -> Result<Extensions> {
        Ok(Extensions { mcp: Some(Arc::new(self.clone())), ..Extensions::default() })
    }
}

/// What outlives the processes.
pub struct World {
    pub script: Script,
    pub store: Store,
    pub slow: Slow,
    /// Without them there are no dynamic steps.
    pub crew: Option<Crew>,
}

pub struct Process {
    pub guarded: Guarded,
    running: Option<Running>,
}

impl World {
    pub fn new() -> Self {
        Self { script: Script::default(), store: Store::memory(), slow: Slow::default(), crew: None }
    }

    /// With a tool that comes back.
    pub fn quick() -> Self {
        Self { slow: Slow { is_quick: true, ..Slow::default() }, ..Self::new() }
    }

    pub async fn built(&self) -> Process {
        let readers =
            ["AUTH_ACCESS_ROLES", "AUTH_READ_ROLES"].map(|name| (name, "[\"READER\", \"WRITER\", \"ADMIN\"]"));
        let mut foundation = Guarded::foundation(&[&ADMINS_WRITE[..], &readers, &[CHAT_ON]].concat());
        foundation.workflows = self.store.repository();
        foundation.store = self.store.clone();
        let mut parts: Vec<Box<dyn Plugin>> = vec![Box::new(self.slow.clone())];
        parts.extend(plugins(&self.script));
        parts.extend(self.crew.iter().flat_map(Crew::plugins));
        Process { guarded: Guarded::on(foundation, parts).await, running: None }
    }

    pub async fn start(&self) -> Process {
        let mut process = self.built().await;
        process.running = Some(process.guarded.api.app.start().await.unwrap());
        process
    }
}

impl Process {
    pub async fn stop(self) {
        self.running.unwrap().stop().await;
    }

    pub async fn call(&self, who: &str, method: &str, path: &str, body: Value, status: u16) -> Value {
        let token = self.guarded.token(who, if who == "ada" { "ADMIN" } else { "WRITER" });
        self.guarded.call(Some(&token), method, path, body).await.expect(status)
    }

    pub async fn get(&self, who: &str, path: &str) -> Value {
        self.call(who, "GET", path, Value::Null, 200).await
    }

    /// A new session of `who`, as its path.
    pub async fn session(&self, who: &str) -> String {
        let made = self.call(who, "POST", SESSIONS, json!({ "op_id": "new" }), 201).await;
        format!("{SESSIONS}/{}", made["session"]["id"].as_str().unwrap())
    }

    pub async fn send(&self, who: &str, session: &str, op: &str, text: &str) -> Value {
        let message = json!({ "op_id": op, "text": text });
        self.call(who, "POST", &format!("{session}/messages"), message, 200).await
    }

    pub async fn state(&self, who: &str, session: &str) -> Value {
        self.get(who, session).await["session"]["state"].clone()
    }

    pub async fn reaches(&self, who: &str, session: &str, state: &str) {
        let what = format!("the state {state}");
        // One that waits to be sent leaves the session idle for a moment.
        let is_waiting =
            async || state == "idle" && self.told(who, session).await.iter().any(|line| line.ends_with(" queued"));
        until(&what, async || self.state(who, session).await == state && !is_waiting().await).await;
    }

    pub async fn entries(&self, who: &str, session: &str) -> Vec<Value> {
        self.get(who, &format!("{session}/entries?after=0")).await.as_array().unwrap().clone()
    }

    /// The transcript in short.
    pub async fn told(&self, who: &str, session: &str) -> Vec<String> {
        let tell = |entry: &Value| {
            let field = |name: &str| entry[name].as_str().unwrap_or_default();
            match field("kind") {
                "user" => format!("user {} {}", field("text"), field("delivery")),
                "tool" => format!("tool {} {}", field("title"), field("status")),
                "question" => format!("asks {}", entry["answers"]),
                kind => format!("{kind} {}", field("text")),
            }
        };
        self.entries(who, session).await.iter().map(tell).collect()
    }

    /// The live changes from now on. Opened by hand: the stream does not end by
    /// itself.
    pub async fn events(&self, who: &str, session: &str) -> BodyDataStream {
        let cursor = self.get(who, session).await["cursor"].as_str().unwrap().to_owned();
        let request = axum::http::Request::builder()
            .uri(format!("{session}/events?cursor={cursor}"))
            .header("authorization", format!("Bearer {}", self.guarded.token(who, "WRITER")))
            .body(Body::empty())
            .unwrap();
        self.guarded.api.app.router().oneshot(request).await.unwrap().into_body().into_data_stream()
    }

    pub async fn set(&self, value: Value) {
        self.call("ada", "PUT", "/api/v1/settings/chat", json!({ "value": value }), 200).await;
    }
}

/// The next draft among `events`.
pub async fn next_draft(events: &mut BodyDataStream) -> Value {
    let draft = async {
        loop {
            let part = String::from_utf8(events.next().await.unwrap().unwrap().to_vec()).unwrap();
            let data = part.lines().filter_map(|line| line.strip_prefix("data: "));
            let mut told = data.map(|data| serde_json::from_str::<Value>(data).unwrap());
            if let Some(draft) = told.find(|event| event["event"] == "draft") {
                return draft["data"].clone();
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), draft).await.unwrap()
}

pub async fn until(what: &str, is_so: impl AsyncFn() -> bool) {
    for _ in 0..1_000 {
        if is_so().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never: {what}");
}

pub const AGAIN: &str = "notice Carrier was interrupted while it worked on this answer, and goes on with it now.";

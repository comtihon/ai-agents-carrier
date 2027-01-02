//! The chat, with a model that follows a script.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carrier_core::ports::{
    ChatEvent, ChatMessage, ChatRequest, ChatResponse, ChatRole, ChatStream, Llm, LlmProvider, McpTools, ToolCall,
    ToolSpec, Usage,
};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_server::app::{Base, Extensions, Foundation, Plugin};
use carrier_server::plugins::chat::ChatPlugin;
use carrier_server::plugins::chat_sessions::ChatSessionsPlugin;
use carrier_server::plugins::management::Toolbox;
use carrier_server::plugins::Links;
use carrier_store::Store;
use futures::StreamExt;

use crate::access::Guarded;
use crate::support::{Api, Reply};

/// Answers in order, and keeps what it was asked.
#[derive(Clone)]
pub struct Script {
    answers: Arc<Mutex<VecDeque<ChatMessage>>>,
    asked: Arc<Mutex<Vec<ChatRequest>>>,
    /// The pieces of the next answer, and whether it breaks off after them.
    /// What is left out is given in one piece.
    pieces: Arc<Mutex<Option<Pieces>>>,
    /// Set when a stream is dropped before its end.
    cancelled: Arc<AtomicBool>,
    /// Of every answer.
    pub usage: Arc<Mutex<Usage>>,
}

impl Default for Script {
    fn default() -> Self {
        let usage = Usage { input_tokens: 7, cache_read_tokens: 3, output_tokens: 2, ..Usage::default() };
        Self {
            answers: Arc::default(),
            asked: Arc::default(),
            pieces: Arc::default(),
            cancelled: Arc::default(),
            usage: Arc::new(Mutex::new(usage)),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum End {
    Whole,
    Broken,
    /// Never: nothing comes after the pieces.
    Silent,
}

type Pieces = (Vec<&'static str>, End);

struct OnDrop(Arc<AtomicBool>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Script {
    pub fn next(&self, answers: Vec<ChatMessage>) {
        self.answers.lock().unwrap().extend(answers);
    }

    /// How the next answer comes.
    pub fn speaks(&self, pieces: Vec<&'static str>, end: End) {
        *self.pieces.lock().unwrap() = Some((pieces, end));
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// How often the model was asked.
    pub fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }

    /// Everything the model was ever asked.
    pub fn requests(&self) -> Vec<ChatRequest> {
        self.asked.lock().unwrap().clone()
    }

    pub fn last(&self) -> ChatRequest {
        self.asked.lock().unwrap().last().unwrap().clone()
    }

    /// The results the model got last, as texts.
    pub fn results(&self) -> Vec<String> {
        let messages = self.last().messages;
        let after = messages.iter().rposition(|m| m.role == ChatRole::Assistant).unwrap();
        messages[after + 1..].iter().map(|m| m.content.clone()).collect()
    }
}

#[async_trait]
impl Llm for Script {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        self.asked.lock().unwrap().push(request);
        let message = self.answers.lock().unwrap().pop_front();
        let message = message.ok_or_else(|| Error::Upstream("the model is out of answers".into()))?;
        let usage = self.usage.lock().unwrap().clone();
        Ok(ChatResponse { message, usage, model: "m".into() })
    }

    async fn chat_stream(&self, request: ChatRequest) -> Result<ChatStream> {
        let answer = self.chat(request).await?;
        let (pieces, end) = self.pieces.lock().unwrap().take().unwrap_or((Vec::new(), End::Whole));
        let mut events: Vec<_> = pieces.iter().map(|piece| Ok(ChatEvent::Text((*piece).to_owned()))).collect();
        if pieces.is_empty() && !answer.message.content.is_empty() {
            events.push(Ok(ChatEvent::Text(answer.message.content.clone())));
        }
        match end {
            End::Whole => events.push(Ok(ChatEvent::Done(answer))),
            End::Broken => events.push(Err(Error::Unavailable("the answer broke off".into()))),
            End::Silent => {
                let guard = OnDrop(Arc::clone(&self.cancelled));
                let silence = futures::stream::once(async move {
                    let _guard = guard;
                    std::future::pending().await
                });
                return Ok(futures::stream::iter(events).chain(silence).boxed());
            }
        }
        Ok(futures::stream::iter(events).boxed())
    }
}

impl LlmProvider for Script {
    fn get(&self, _: Option<&str>) -> Result<Arc<dyn Llm>> {
        Ok(Arc::new(self.clone()))
    }

    fn names(&self) -> Vec<String> {
        vec!["m".into()]
    }
}

/// An MCP server with a tool of its own, one named like one of carrier's, and
/// one that reaches every data source.
struct Server;

#[async_trait]
impl McpTools for Server {
    async fn list(&self) -> Result<Vec<ToolSpec>> {
        let tool = |name: &str| ToolSpec { name: name.into(), description: "theirs".into(), input_schema: json!({}) };
        Ok(vec![tool("jira_search"), tool("list_workflows"), tool("ds_shop_orders")])
    }

    async fn call(&self, tool: &str, _: Object) -> Result<Value> {
        Ok(json!({ "content": [{ "type": "text", "text": format!("{tool} was called") }] }))
    }
}

pub struct Outside(pub Script);

#[async_trait]
impl Plugin for Outside {
    async fn extend(&self, _: &Base) -> Result<Extensions> {
        Ok(Extensions { llms: Some(Arc::new(self.0.clone())), mcp: Some(Arc::new(Server)), ..Extensions::default() })
    }
}

pub const CHAT_ON: (&str, &str) = ("CHAT_ENABLED", "true");

pub fn plugins(script: &Script) -> Vec<Box<dyn Plugin>> {
    let (toolbox, links) = (Arc::new(Toolbox::default()), Arc::new(Links::default()));
    vec![
        Box::new(Outside(script.clone())),
        Box::new(ChatSessionsPlugin::new(Arc::clone(&toolbox), Arc::clone(&links))),
        Box::new(ChatPlugin::new(toolbox, links)),
    ]
}

async fn api(script: &Script, store: &Store) -> Api {
    let mut foundation = Foundation::memory(&[CHAT_ON]).unwrap();
    foundation.workflows = store.repository();
    foundation.store = store.clone();
    Api::from(foundation, plugins(script)).await
}

pub fn text(content: &str) -> ChatMessage {
    ChatMessage::new(ChatRole::Assistant, content)
}

pub fn calls(content: &str, calls: &[(&str, Value)]) -> ChatMessage {
    let call = |(i, (name, arguments)): (usize, &(&str, Value))| ToolCall {
        id: format!("c{i}"),
        name: (*name).into(),
        arguments: arguments.clone(),
    };
    ChatMessage { tool_calls: calls.iter().enumerate().map(call).collect(), ..text(content) }
}

#[track_caller]
pub fn events(reply: Reply) -> Vec<Value> {
    assert_eq!(reply.status.as_u16(), 200);
    let body = String::from_utf8(reply.bytes).unwrap();
    let event = |part: &str| serde_json::from_str(part.strip_prefix("data: ").unwrap()).unwrap();
    // A comment only keeps the connection open.
    body.split_terminator("\n\n").filter(|part| !part.starts_with(':')).map(event).collect()
}

async fn say(api: &Api, thread: Value, message: &str) -> Vec<Value> {
    events(api.post("/api/v1/chat", json!({ "message": message, "thread_id": thread })).await)
}

fn gate() -> Value {
    json!({ "id": "gate", "name": "Gäte", "description": " Asks. ", "steps": [
        { "id": "ask", "type": "human_approval", "message": "Go?" },
    ]})
}

/// Byte by byte what the web UI reads.
#[tokio::test]
async fn the_stream_has_the_form_clients_read() {
    let script = Script::default();
    let api = api(&script, &Store::memory()).await;
    api.post("/api/v1/workflows", gate()).await.expect(201);
    let run = json!({ "workflow_id": "gate", "request": "go" });
    script.next(vec![calls("On it…", &[("run_workflow", run)]), text("Started.")]);
    let reply = api.post("/api/v1/chat", json!({ "message": "run it", "thread_id": "t1" })).await;
    assert_eq!(reply.headers["content-type"], "text/event-stream; charset=utf-8");
    assert_eq!(reply.headers["cache-control"], "no-cache");
    assert_eq!(reply.headers["x-accel-buffering"], "no");
    let runs = api.get("/api/v1/workflows/runs").await.expect(200);
    let run = runs["runs"][0]["id"].as_str().unwrap();
    let expected = [
        r#"data: {"type": "token", "content": "On it\u2026"}"#.to_owned(),
        format!(
            r#"data: {{"type": "workflow_started", "run_id": "{run}", "workflow_id": "gate", "workflow_name": "G\u00e4te"}}"#
        ),
        r#"data: {"type": "token", "content": "Started."}"#.into(),
        r#"data: {"type": "done", "thread_id": "t1"}"#.into(),
        String::new(),
    ];
    assert_eq!(String::from_utf8(reply.bytes).unwrap(), expected.join("\n\n"));

    let request = script.last();
    assert!(request.messages[0].content.ends_with("\n\nAvailable workflows:\n- **gate**: Asks."));
    let named = |name: &str| request.tools.iter().filter(|tool| tool.name == name).collect::<Vec<_>>();
    assert_eq!((named("ask_user").len(), named("jira_search").len(), named("ds_shop_orders").len()), (1, 1, 0));
    assert!(matches!(named("list_workflows")[..], [tool] if tool.description != "theirs"));
}

/// One event per piece of the text, as the model writes it.
#[tokio::test]
async fn an_answer_is_shown_while_it_is_written() {
    let script = Script::default();
    let api = api(&script, &Store::memory()).await;
    let pieces = vec!["Grüße. ", "Two ", "words\n"];
    script.next(vec![text(&pieces.concat())]);
    *script.pieces.lock().unwrap() = Some((pieces, End::Whole));
    let reply = api.post("/api/v1/chat", json!({ "message": "hi", "thread_id": "t" })).await;
    let expected = [
        r#"data: {"type": "token", "content": "Gr\u00fc\u00dfe. "}"#,
        r#"data: {"type": "token", "content": "Two "}"#,
        r#"data: {"type": "token", "content": "words\n"}"#,
        r#"data: {"type": "done", "thread_id": "t"}"#,
        "",
    ];
    assert_eq!(String::from_utf8(reply.bytes).unwrap(), expected.join("\n\n"));
}

#[tokio::test]
async fn a_secret_cut_in_two_is_shown_and_stored_masked() {
    let script = Script::default();
    let api = api(&script, &Store::memory()).await;
    let pieces = vec!["It is ghp_0123456789abc", "defghijklmnopqrstuvwxyz", ", see"];
    script.next(vec![text(&pieces.concat()), text("Bye")]);
    *script.pieces.lock().unwrap() = Some((pieces, End::Whole));
    let shown: String = say(&api, json!("t"), "tell me").await.iter().filter_map(|e| e["content"].as_str()).collect();
    assert_eq!(shown, "It is [REDACTED], see");
    say(&api, json!("t"), "again").await;
    assert_eq!(script.last().messages[2].content, "It is [REDACTED], see");
}

#[tokio::test]
async fn an_answer_that_breaks_off_is_an_error_and_not_kept() {
    let script = Script::default();
    let api = api(&script, &Store::memory()).await;
    script.next(vec![calls("I will", &[("run_workflow", json!({}))]), text("Here")]);
    *script.pieces.lock().unwrap() = Some((vec!["I ", "will"], End::Broken));
    let events = say(&api, json!("t"), "one").await;
    let token = |text: &str| json!({ "type": "token", "content": text });
    assert_eq!(events, [token("I "), token("will"), json!({ "type": "error", "message": "the answer broke off" })]);
    say(&api, json!("t"), "two").await;
    let said: Vec<String> = script.last().messages[1..].iter().map(|m| m.content.clone()).collect();
    assert_eq!(said, ["one", "two"]);
}

#[tokio::test]
async fn a_client_that_goes_away_ends_the_request_to_the_model() {
    let script = Script::default();
    let api = api(&script, &Store::memory()).await;
    script.next(vec![text("")]);
    *script.pieces.lock().unwrap() = Some((vec!["Well, "], End::Silent));
    let request = axum::http::Request::post("/api/v1/chat").header("content-type", "application/json");
    let request = request.body(axum::body::Body::from(json!({ "message": "hi" }).to_string())).unwrap();
    let response = tower::ServiceExt::oneshot(api.app.router(), request).await.unwrap();
    let mut body = response.into_body().into_data_stream();
    assert!(String::from_utf8(body.next().await.unwrap().unwrap().to_vec()).unwrap().contains("Well, "));
    assert!(!script.cancelled.load(Ordering::SeqCst));
    drop(body);
    assert!(script.cancelled.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_new_conversation_gets_an_id() {
    let script = Script::default();
    let api = api(&script, &Store::memory()).await;
    script.next(vec![text("Hi")]);
    let done = say(&api, Value::Null, "hello").await.pop().unwrap();
    assert_eq!(done["type"], "done");
    assert!(uuid::Uuid::parse_str(done["thread_id"].as_str().unwrap()).is_ok());
}

/// The question is asked by one process and answered in another.
#[tokio::test]
async fn a_conversation_survives_a_restart() {
    let (script, store) = (Script::default(), Store::memory());
    let first = api(&script, &store).await;
    let ask = json!({ "questions": ["Which one?", "Why?"] });
    script.next(vec![calls("", &[("ask_user", ask), ("jira_search", json!({}))])]);
    let asked = say(&first, json!("t"), "do it").await;
    assert_eq!(asked, [json!({ "type": "ask_context", "questions": ["Which one?", "Why?"], "thread_id": "t" })]);
    drop(first);

    let second = api(&script, &store).await;
    script.next(vec![text("Thanks")]);
    let resume = json!({ "thread_id": "t", "answers": { "0": " that " } });
    let resumed = events(second.post("/api/v1/chat/resume", resume.clone()).await);
    assert_eq!(resumed, [json!({ "type": "token", "content": "Thanks" }), json!({ "type": "done", "thread_id": "t" })]);
    assert_eq!(script.results(), ["jira_search was called", "Q: Which one?\nA: that\nQ: Why?\nA: "]);
    assert_eq!(script.last().messages[1].content, "do it");

    let again = events(second.post("/api/v1/chat/resume", resume).await);
    assert_eq!(again, [json!({ "type": "error", "message": "Conversation 't' does not wait for answers" })]);
}

#[tokio::test]
async fn a_failure_ends_the_stream_and_the_conversation_goes_on() {
    let script = Script::default();
    let api = api(&script, &Store::memory()).await;
    let failed = say(&api, json!("t"), "one").await;
    assert_eq!(failed, [json!({ "type": "error", "message": "the model is out of answers" })]);
    script.next(vec![text("Here")]);
    assert_eq!(say(&api, json!("t"), "two").await.len(), 2);
    let said: Vec<String> = script.last().messages[1..].iter().map(|m| m.content.clone()).collect();
    assert_eq!(said, ["one", "two"]);
}

/// The model acts for whoever chats, and for nobody else.
#[tokio::test]
async fn tools_run_with_the_permissions_of_the_caller() {
    let script = Script::default();
    let guarded = Guarded::with(&[CHAT_ON], plugins(&script)).await;
    let (ann, bob) = (guarded.token("ann", "WRITER"), guarded.token("bob", "WRITER"));
    let mut secret = gate();
    secret["visibility"] = "private".into();
    guarded.call(Some(&ann), "POST", "/api/v1/workflows", secret).await.expect(201);
    let source = json!({ "id": "shop", "name": "Shop", "base_url": "https://shop.example.com", "visibility": "private",
        "operations": [{ "name": "orders", "path": "/orders" }] });
    guarded.call(Some(&guarded.token("root", "ADMIN")), "POST", "/api/v1/datasources", source).await;

    let tools = [
        ("get_workflow", json!({ "workflow_id": "gate" })),
        (
            "create_datasource",
            json!({ "source_id": "s", "name": "S", "base_url": "https://s.example.com", "operations_json": "[]" }),
        ),
        ("ds_shop_orders", json!({})),
    ];
    script.next(vec![calls("", &tools), text("No.")]);
    let chat = json!({ "message": "show me", "thread_id": "of-bob" });
    events(guarded.call(Some(&bob), "POST", "/api/v1/chat", chat.clone()).await);
    let results = script.results();
    assert!(results[0].contains("not found"), "{results:?}");
    assert!(results[1].contains("requires the 'admin' permission"), "{results:?}");
    assert!(results[2].contains("not granted"), "{results:?}");
    assert!(!script.last().messages[0].content.contains("**gate**"), "hidden workflows are not in the prompt");

    // Somebody else's conversation is not there.
    let refused = events(guarded.call(Some(&ann), "POST", "/api/v1/chat", chat).await);
    assert_eq!(refused, [json!({ "type": "error", "message": "Conversation 'of-bob' not found; start a new one" })]);
    let rea = guarded.token("rea", "READER");
    guarded.call(Some(&rea), "POST", "/api/v1/chat", json!({ "message": "x" })).await.expect(403);
}

#[tokio::test]
async fn copilotkit_shows_its_actions_and_runs_them() {
    let api = api(&Script::default(), &Store::memory()).await;
    api.post("/api/v1/workflows", gate()).await.expect(201);
    for (method, path, body) in
        [("GET", "/copilotkit", None), ("POST", "/copilotkit", None), ("POST", "/copilotkit/info", Some(json!({})))]
    {
        let info = api.call(method, path, body.as_ref()).await.expect(200);
        let names: Vec<&str> =
            info["actions"].as_array().unwrap().iter().map(|a| a["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["listGraphs", "startGraphRun", "getGraphRun", "approveGraphRun", "rejectGraphRun"]);
        assert_eq!(info["agents"][1]["type"], "langgraph_agui");
    }
    let start = json!({ "arguments": { "graph_id": "gate", "request": "go" } });
    let started = api.post("/copilotkit/action/startGraphRun", start).await.expect(200);
    let run = started["result"]["thread_id"].as_str().unwrap();
    api.until(&format!("/api/v1/workflows/runs/{run}"), "/status", "waiting_approval").await;
    let approve = json!({ "name": "approveGraphRun", "arguments": { "graph_id": "gate", "thread_id": run } });
    assert_eq!(api.post("/copilotkit/actions/execute", approve).await.expect(200)["result"]["graph_id"], "gate");
    for (method, path, body, status, expected) in [
        ("POST", "/copilotkit/info", None, 400, json!({ "detail": "Request body is required" })),
        ("PUT", "/copilotkit/x", Some(json!({})), 404, json!({ "detail": "Not found" })),
        ("POST", "/copilotkit/actions/execute", Some(json!({})), 400, json!({ "detail": "name is required" })),
        ("POST", "/copilotkit/action/no", Some(json!({})), 404, json!({ "error": "Action 'no' not found." })),
        ("POST", "/copilotkit/agent/no", Some(json!({})), 404, json!({ "error": "Agent 'no' not found." })),
    ] {
        assert_eq!(api.call(method, path, body.as_ref()).await.expect(status), expected, "{method} {path}");
    }
    api.post("/copilotkit/agent/default", json!({})).await.expect(501);
}

/// What the trace panel of the web UI reads.
#[tokio::test]
async fn a_run_records_what_its_steps_asked_the_model() {
    let script = Script::default();
    let api = api(&script, &Store::memory()).await;
    let workflow =
        json!({ "id": "wf", "name": "W", "steps": [{ "id": "ask", "type": "llm", "user_template": "hello" }] });
    api.post("/api/v1/workflows", workflow).await.expect(201);
    script.next(vec![text("hi there")]);
    let run = api.post("/api/v1/workflows/runs", json!({ "workflow_id": "wf", "user_request": "go" })).await;
    let run: Value = serde_json::from_slice(&run.bytes).unwrap();
    assert!(run["id"].is_string(), "{run}");
    let path = format!("/api/v1/workflows/runs/{}", run["id"].as_str().unwrap());
    api.until(&path, "/status", "completed").await;
    let trace = api.get(&format!("{path}/trace")).await.expect(200)["trace_data"].clone();
    assert_eq!(trace["state_transitions"][0]["node"], "ask", "{trace}");
    assert_eq!(trace["llm_calls"].as_array().unwrap().len(), 1, "{trace}");
    assert!(trace["latency_ms"].as_f64().unwrap() > 0.0, "{trace}");
    assert_eq!(trace["errors"], json!([]));
}

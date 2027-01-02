//! Sessions of `/chat2` that name no agent, answered by a model that follows a
//! script, across restarts of carrier.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_auth::directory::User;
use carrier_core::ports::{McpTools, ToolSpec};
use carrier_core::{json, Object, Result, Value};
use carrier_server::app::{Base, Extensions, Plugin, Running};
use carrier_store::Store;
use futures::StreamExt;
use tower::ServiceExt;

use crate::access::{Guarded, ADMINS_WRITE};
use crate::chat::{calls, plugins, text, End, Script, CHAT_ON};

const SESSIONS: &str = "/api/v1/chat2/sessions";

/// An MCP server with one tool, which never comes back unless it is quick. It
/// counts its calls.
#[derive(Clone, Default)]
struct Slow(Arc<AtomicUsize>, bool);

#[async_trait]
impl McpTools for Slow {
    async fn list(&self) -> Result<Vec<ToolSpec>> {
        Ok(vec![ToolSpec { name: "deploy".into(), description: "Deploys.".into(), input_schema: json!({}) }])
    }

    async fn call(&self, _: &str, _: Object) -> Result<Value> {
        self.0.fetch_add(1, Ordering::SeqCst);
        if self.1 {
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
struct World {
    script: Script,
    store: Store,
    slow: Slow,
}

struct Process {
    guarded: Guarded,
    running: Option<Running>,
}

impl World {
    fn new() -> Self {
        Self { script: Script::default(), store: Store::memory(), slow: Slow::default() }
    }

    async fn built(&self) -> Process {
        let readers =
            ["AUTH_ACCESS_ROLES", "AUTH_READ_ROLES"].map(|name| (name, "[\"READER\", \"WRITER\", \"ADMIN\"]"));
        let mut foundation = Guarded::foundation(&[&ADMINS_WRITE[..], &readers, &[CHAT_ON]].concat());
        foundation.workflows = self.store.repository();
        foundation.store = self.store.clone();
        let mut parts: Vec<Box<dyn Plugin>> = vec![Box::new(self.slow.clone())];
        parts.extend(plugins(&self.script));
        Process { guarded: Guarded::on(foundation, parts).await, running: None }
    }

    async fn start(&self) -> Process {
        let mut process = self.built().await;
        process.running = Some(process.guarded.api.app.start().await.unwrap());
        process
    }
}

impl Process {
    async fn stop(self) {
        self.running.unwrap().stop().await;
    }

    async fn call(&self, who: &str, method: &str, path: &str, body: Value, status: u16) -> Value {
        let token = self.guarded.token(who, if who == "ada" { "ADMIN" } else { "WRITER" });
        self.guarded.call(Some(&token), method, path, body).await.expect(status)
    }

    async fn get(&self, who: &str, path: &str) -> Value {
        self.call(who, "GET", path, Value::Null, 200).await
    }

    /// A new session of `who`, as its path.
    async fn session(&self, who: &str) -> String {
        let made = self.call(who, "POST", SESSIONS, json!({ "op_id": "new" }), 201).await;
        format!("{SESSIONS}/{}", made["session"]["id"].as_str().unwrap())
    }

    async fn send(&self, who: &str, session: &str, op: &str, text: &str) -> Value {
        let message = json!({ "op_id": op, "text": text });
        self.call(who, "POST", &format!("{session}/messages"), message, 200).await
    }

    async fn state(&self, who: &str, session: &str) -> Value {
        self.get(who, session).await["session"]["state"].clone()
    }

    async fn reaches(&self, who: &str, session: &str, state: &str) {
        let what = format!("the state {state}");
        // One that waits to be sent leaves the session idle for a moment.
        let is_waiting =
            async || state == "idle" && self.told(who, session).await.iter().any(|line| line.ends_with(" queued"));
        until(&what, async || self.state(who, session).await == state && !is_waiting().await).await;
    }

    async fn entries(&self, who: &str, session: &str) -> Vec<Value> {
        self.get(who, &format!("{session}/entries?after=0")).await.as_array().unwrap().clone()
    }

    /// The transcript in short.
    async fn told(&self, who: &str, session: &str) -> Vec<String> {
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

    async fn set(&self, value: Value) {
        self.call("ada", "PUT", "/api/v1/settings/chat", json!({ "value": value }), 200).await;
    }
}

async fn until(what: &str, is_so: impl AsyncFn() -> bool) {
    for _ in 0..1_000 {
        if is_so().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never: {what}");
}

const AGAIN: &str = "notice Carrier was interrupted while it worked on this answer, and goes on with it now.";

#[tokio::test]
async fn a_question_is_answered_in_a_session_without_an_agent() {
    let world = World::new();
    let process = world.start().await;
    let made = process.call("ann", "POST", SESSIONS, json!({ "op_id": "new", "visibility": "private" }), 201).await;
    let shown = &made["session"];
    assert_eq!((&shown["assistant"], &shown["title"], &shown["agent"]), (&json!(true), &json!(""), &Value::Null));
    let session = format!("{SESSIONS}/{}", shown["id"].as_str().unwrap());

    world.script.next(vec![calls("Let me see. ", &[("list_workflows", json!({}))]), text("None."), text("Bye.")]);
    process
        .send("ann", &session, "m1", "Which workflows?\nAll of them. ghp_0123456789abcdefghijklmnopqrstuvwxyz")
        .await;
    process.reaches("ann", &session, "idle").await;
    let expected = [
        "user Which workflows?\nAll of them. [REDACTED] sent",
        "agent Let me see. ",
        "tool list_workflows completed",
        "agent None.",
    ];
    assert_eq!(process.told("ann", &session).await, expected);
    assert_eq!(process.get("ann", &session).await["session"]["title"], "Which workflows?");

    process.send("ann", &session, "m2", "Thanks").await;
    until("an answer", async || process.told("ann", &session).await.last().unwrap() == "agent Bye.").await;
    let history: Vec<_> = world.script.last().messages.into_iter().map(|message| message.content).collect();
    assert_eq!((history.len(), history[4].as_str(), history[5].as_str()), (6, "None.", "Thanks"));

    let id = session.rsplit('/').next().unwrap();
    process.call("ada", "GET", &session, Value::Null, 404).await;
    process.call("ann", "GET", &format!("/api/v1/chat/threads/{id}"), Value::Null, 404).await;
    assert_eq!(process.get("ann", "/api/v1/chat/threads").await["threads"], json!([]));
    process.call("ann", "POST", SESSIONS, json!({ "op_id": "b", "visibility": "team" }), 422).await;
    process.call("ann", "PATCH", &session, json!({ "model": "x" }), 422).await;
    process.stop().await;
}

#[tokio::test]
async fn tools_run_with_the_permissions_of_whoever_writes() {
    let world = World::new();
    let process = world.start().await;
    let secret = json!({ "id": "secret", "name": "S", "visibility": "private", "steps": [
        { "id": "ask", "type": "human_approval", "message": "Go?" },
    ] });
    process.call("ann", "POST", "/api/v1/workflows", secret, 201).await;
    let tools = [
        ("get_workflow", json!({ "workflow_id": "secret" })),
        ("delete_runtime_pool", json!({ "pool_id": "p" })),
        (
            "create_datasource",
            json!({ "source_id": "s", "name": "S", "base_url": "https://s.example.com", "operations_json": "[]" }),
        ),
    ];
    world.script.next(vec![calls("", &tools), text("No.")]);
    let session = process.session("bob").await;
    process.send("bob", &session, "m1", "show me").await;
    until("an answer", async || process.told("bob", &session).await.len() == 5).await;
    let results = world.script.results();
    assert!(results[0].contains("not found"), "{results:?}");
    assert!(results[2].contains("requires the 'admin' permission"), "{results:?}");
    process.stop().await;
}

#[tokio::test]
async fn a_restart_in_the_middle_of_an_answer_gives_it_again() {
    let world = World::new();
    let first = world.start().await;
    let session = first.session("ann").await;
    world.script.next(vec![text("Half an answer"), text("A whole answer.")]);
    world.script.speaks(vec!["Half "], End::Silent);
    first.send("ann", &session, "m1", "Tell me").await;
    until("a part of it", async || first.told("ann", &session).await.last().unwrap() == "agent Half ").await;
    first.stop().await;
    assert!(world.script.is_cancelled());

    let second = world.start().await;
    second.reaches("ann", &session, "idle").await;
    let expected = ["user Tell me sent", "agent Half ", AGAIN, "agent A whole answer."];
    assert_eq!(second.told("ann", &session).await, expected);
    let asked: Vec<_> = world.script.last().messages.into_iter().skip(1).map(|message| message.content).collect();
    assert_eq!((world.script.asked(), asked), (2, vec!["Tell me".to_owned()]), "the model gets the message once");
    second.stop().await;
}

#[tokio::test]
async fn a_tool_that_was_interrupted_is_not_run_again() {
    let world = World::new();
    let first = world.start().await;
    let session = first.session("ann").await;
    world.script.next(vec![calls("", &[("deploy", json!({ "to": "production" }))]), text("Look whether it is there.")]);
    first.send("ann", &session, "m1", "Deploy").await;
    until("the call", async || world.slow.0.load(Ordering::SeqCst) == 1).await;
    until("its entry", async || first.told("ann", &session).await.len() == 2).await;
    first.stop().await;

    let second = world.start().await;
    second.reaches("ann", &session, "idle").await;
    let expected = ["user Deploy sent", "tool deploy failed", AGAIN, "agent Look whether it is there."];
    assert_eq!(second.told("ann", &session).await, expected);
    assert_eq!(world.slow.0.load(Ordering::SeqCst), 1);
    assert!(world.script.results()[0].contains("was interrupted"), "{:?}", world.script.results());
    second.stop().await;
}

/// Wherever it stops: one message, one call at most, and an answer.
#[tokio::test]
async fn an_answer_comes_whenever_carrier_is_restarted() {
    let mut restarted = 0;
    for steps in 0..60 {
        let world = World { slow: Slow(Arc::default(), true), ..World::new() };
        let first = world.start().await;
        let session = first.session("ann").await;
        world.script.next(vec![calls("", &[("deploy", json!({}))])]);
        world.script.next(vec![text("Done."); 3]);
        first.send("ann", &session, "m1", "Deploy").await;
        for _ in 0..steps {
            tokio::task::yield_now().await;
        }
        first.stop().await;

        let second = world.start().await;
        second.reaches("ann", &session, "idle").await;
        let told = second.told("ann", &session).await;
        let count = |begin: &str| told.iter().filter(|line| line.starts_with(begin)).count();
        assert_eq!((count("user"), told.last().unwrap().as_str()), (1, "agent Done."), "after {steps}: {told:?}");
        assert!(count("tool") <= 1 && world.slow.0.load(Ordering::SeqCst) <= 1, "after {steps}: {told:?}");
        restarted += count(AGAIN);
        second.stop().await;
    }
    assert!(restarted > 0, "none of them stopped in the middle");
}

#[tokio::test]
async fn a_question_to_the_person_outlives_a_restart() {
    let world = World::new();
    let first = world.start().await;
    let session = first.session("ann").await;
    let asks = json!({ "questions": ["Which one?", "Since when?"] });
    world.script.next(vec![calls("", &[("ask_user", asks.clone())]), calls("", &[("ask_user", asks)]), text("Fine.")]);
    first.send("ann", &session, "m1", "Fix it").await;
    first.reaches("ann", &session, "needs_you").await;
    first.stop().await;

    let second = world.start().await;
    let question = second.entries("ann", &session).await.pop().unwrap();
    assert_eq!(question["questions"][1], json!({ "question": "Since when?", "options": [] }));
    let answers = json!({ "op_id": "a1", "entry": question["id"], "answers": ["the report", "today"] });
    second.call("ann", "POST", &format!("{session}/answers"), answers.clone(), 200).await;
    until("the next question", async || second.entries("ann", &session).await.len() == 3).await;
    assert_eq!(world.script.results(), ["Q: Which one?\nA: the report\nQ: Since when?\nA: today"]);

    // Another message is no answer.
    second.send("ann", &session, "m2", "Never mind").await;
    until("an answer", async || second.told("ann", &session).await.last().unwrap() == "agent Fine.").await;
    let expected =
        ["user Fix it sent", "asks [\"the report\",\"today\"]", "asks []", "user Never mind sent", "agent Fine."];
    assert_eq!(second.told("ann", &session).await, expected);
    assert_eq!(world.script.asked(), 3);
    second.stop().await;
}

#[tokio::test]
async fn an_answer_can_be_interrupted() {
    let world = World::new();
    let process = world.start().await;
    let session = process.session("ann").await;
    world.script.next(vec![text("Well "), text("Hello.")]);
    world.script.speaks(vec!["Well "], End::Silent);
    process.send("ann", &session, "m1", "Tell me").await;
    until("a part of it", async || process.told("ann", &session).await.len() == 2).await;
    process.call("ann", "POST", &format!("{session}/interrupt"), json!({ "op_id": "i1" }), 204).await;
    process.reaches("ann", &session, "idle").await;
    until("the end of the request", async || world.script.is_cancelled()).await;
    process.send("ann", &session, "m2", "Hi").await;
    until("an answer", async || process.told("ann", &session).await.last().unwrap() == "agent Hello.").await;
    let expected = ["user Tell me sent", "agent Well ", "notice Interrupted.", "user Hi sent", "agent Hello."];
    assert_eq!(process.told("ann", &session).await, expected);
    process.stop().await;
}

#[tokio::test]
async fn a_cap_warns_once_and_then_holds_messages() {
    let world = World::new();
    let process = world.start().await;
    let caps = |messages: u64| json!({ "users": [{ "user_id": "ann", "caps": { "messages": messages } }] });
    process.set(caps(5)).await;
    let session = process.session("ann").await;
    world.script.next(vec![text("Yes."); 7]);
    for number in 1..=5 {
        process.send("ann", &session, &format!("m{number}"), "go").await;
        let answered = async || {
            let told = process.told("ann", &session).await;
            told.iter().filter(|line| *line == "agent Yes.").count() == number
        };
        until("an answer", answered).await;
        process.reaches("ann", &session, "idle").await;
    }
    let notices = async || {
        let told = process.told("ann", &session).await;
        told.into_iter().filter(|line| line.starts_with("notice")).collect::<Vec<_>>()
    };
    let warned = notices().await;
    assert!(warned.len() == 1 && warned[0].contains("used up to 80 %"), "{warned:?}");

    let more = json!({ "op_id": "m6", "text": "more" });
    let refused = process.call("ann", "POST", &format!("{session}/messages"), more, 409).await;
    assert!(refused["detail"].as_str().unwrap().contains("Your limit for the chat is used up until"), "{refused}");
    // That one arrived before, which its client may not know.
    process.send("ann", &session, "m5", "go").await;
    assert_eq!(world.script.asked(), 5);
    process.stop().await;
}

#[tokio::test]
async fn a_cap_holds_messages_that_wait() {
    let world = World::new();
    let before = world.built().await;
    let caps = |messages: u64| json!({ "users": [{ "user_id": "ann", "caps": { "messages": messages } }] });
    before.set(caps(1)).await;
    let session = before.session("ann").await;
    before.send("ann", &session, "m1", "one").await;
    before.send("ann", &session, "m2", "two").await;
    drop(before);

    world.script.next(vec![text("Yes."); 3]);
    let process = world.start().await;
    process.reaches("ann", &session, "out_of_quota").await;
    let told = process.told("ann", &session).await;
    assert!(told.contains(&"user two queued".to_owned()), "{told:?}");
    assert!(told.last().unwrap().contains("Your message waits"), "{told:?}");

    process.set(caps(100)).await;
    process.send("ann", &session, "m3", "three").await;
    until("both answers", async || world.script.asked() == 3).await;
    let usage = process.get("ann", "/api/v1/chat/usage").await;
    assert_eq!(usage["usage"][0]["used"]["messages"], 3, "{usage}");
    process.stop().await;
}

/// The person is not there when a message that waited is sent.
#[tokio::test]
async fn a_waiting_message_is_not_answered_for_who_lost_the_role() {
    let world = World::new();
    let before = world.built().await;
    let session = before.session("ann").await;
    before.send("ann", &session, "m1", "go").await;
    let users = world.store.repository::<User>();
    let mut ann = users.get("ann").await.unwrap().unwrap();
    ann.roles = Some(vec!["READER".into()]);
    users.put(&ann).await.unwrap();
    drop(before);

    let process = world.start().await;
    let (reader, path) = (process.guarded.token("ann", "READER"), format!("{session}/entries?after=1"));
    let told = async || process.guarded.call(Some(&reader), "GET", &path, Value::Null).await.expect(200);
    until("a word about it", async || told().await[0]["text"].is_string()).await;
    let why = told().await[0]["text"].as_str().unwrap().to_owned();
    assert!(why.contains("you may not use the agent now"), "{why}");
    assert_eq!(world.script.asked(), 0);
    let message = json!({ "op_id": "m2", "text": "go" });
    process.guarded.call(Some(&reader), "POST", &format!("{session}/messages"), message).await.expect(403);
    let can = process.guarded.call(Some(&reader), "GET", "/api/v1/chat2/capabilities", Value::Null).await.expect(200);
    assert_eq!(can["features"], json!([]));
    process.stop().await;
}

/// The stream is opened by hand: it does not end by itself.
#[tokio::test]
async fn a_draft_comes_live_and_can_be_found_later() {
    let world = World::new();
    let process = world.start().await;
    let session = process.session("ann").await;
    let cursor = process.get("ann", &session).await["cursor"].as_str().unwrap().to_owned();
    let request = axum::http::Request::builder()
        .uri(format!("{session}/events?cursor={cursor}"))
        .header("authorization", format!("Bearer {}", process.guarded.token("ann", "WRITER")))
        .body(axum::body::Body::empty())
        .unwrap();
    let mut events = process.guarded.api.app.router().oneshot(request).await.unwrap().into_body().into_data_stream();

    let steps = json!([{ "id": "a", "type": "human_approval", "message": "Go?" }]).to_string();
    let create =
        json!({ "workflow_id": "new", "name": "New", "description": "", "steps_json": steps, "message": "Begin" });
    world.script.next(vec![calls("", &[("create_workflow", create)]), text("Look at it.")]);
    process.send("ann", &session, "m1", "Draft one").await;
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
    let draft = tokio::time::timeout(Duration::from_secs(10), draft).await.unwrap();
    let head = (&draft["workflow_id"], &draft["is_new"], &draft["revision"], &draft["message"]);
    assert_eq!(head, (&json!("new"), &json!(true), &json!(1), &json!("Begin")));
    assert_eq!((draft["definition"]["steps"][0]["id"].as_str(), draft.get("type")), (Some("a"), None));
    assert!(draft["changes"].is_array());

    process.reaches("ann", &session, "idle").await;
    assert_eq!(process.get("ann", &session).await["session"]["drafts"], json!(["new"]));
    assert_eq!(process.get("ann", "/api/v1/drafts/workflows/new").await["revision"], 1);
    process.call("ann", "DELETE", "/api/v1/drafts/workflows/new", Value::Null, 204).await;
    assert_eq!(process.get("ann", &session).await["session"]["drafts"], json!([]));
    assert_eq!(process.get("ann", SESSIONS).await[0]["drafts"], json!([]));
    process.stop().await;
}

/// The conversation of a closed session is forgotten, its transcript is not.
#[tokio::test]
async fn closing_a_session_ends_the_answer() {
    let world = World::new();
    let process = world.start().await;
    let session = process.session("ann").await;
    world.script.next(vec![text("Well ")]);
    world.script.speaks(vec!["Well "], End::Silent);
    process.send("ann", &session, "m1", "Tell me").await;
    until("a part of it", async || process.told("ann", &session).await.len() == 2).await;
    process.call("ann", "DELETE", &session, Value::Null, 204).await;
    until("the end of the request", async || world.script.is_cancelled()).await;
    assert_eq!(process.state("ann", &session).await, "closed");
    assert_eq!(process.told("ann", &session).await, ["user Tell me sent", "agent Well "]);
    process.stop().await;
}

#[tokio::test]
async fn nothing_of_the_chat_works_while_it_is_off() {
    let script = Script::default();
    let off = Guarded::with(&ADMINS_WRITE, plugins(&script)).await;
    let ann = off.token("ann", "WRITER");
    let requests = [
        ("POST", "/api/v1/chat", json!({ "message": "hi" })),
        ("GET", "/api/v1/chat/threads", Value::Null),
        ("GET", "/copilotkit", Value::Null),
        ("POST", "/copilotkit/info", json!({})),
        ("GET", SESSIONS, Value::Null),
        ("POST", SESSIONS, json!({ "op_id": "new" })),
        ("GET", "/api/v1/chat2/agents", Value::Null),
    ];
    for (method, path, body) in requests {
        let refused = off.call(Some(&ann), method, path, body.clone()).await.expect(503);
        assert!(refused["detail"].as_str().unwrap().contains("CHAT_ENABLED"), "{method} {path}: {refused}");
        off.call(None, method, path, body).await.expect(401);
    }
    let can = off.call(Some(&ann), "GET", "/api/v1/chat2/capabilities", Value::Null).await.expect(200);
    assert_eq!(can, json!({ "user_id": "ann", "features": [], "visibility": ["private"] }));
    assert_eq!(script.asked(), 0);
}

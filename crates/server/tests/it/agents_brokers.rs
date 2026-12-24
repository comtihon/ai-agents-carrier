//! `/llm-proxy` and `/mcp/proxy` on real sockets, with a grant and an upstream
//! that notes what it is sent.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use axum::{Json, Router};
use carrier_auth::grants::{AgentGrant, GrantAuthority, GrantKey};
use carrier_core::{json, Value};
use carrier_server::app::Foundation;
use carrier_store::Store;
use futures::StreamExt;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Notify};

use crate::agents::{serve, Served};
use crate::support::Api;

const SIGNING: &str = "unit-test-agent-grant-signing-key-0123456789";
const LLM_KEY: &str = "sk-real-provider-key-0123456789";
const MCP_KEY: &str = "mcp-real-server-key-0123456789";
const SOON: Duration = Duration::from_secs(10);

#[derive(Clone)]
struct Seen {
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|value| value.to_str().unwrap())
    }
}

#[derive(Default)]
struct Upstream {
    seen: Mutex<Vec<Seen>>,
    /// Lets a stream go on after its first event.
    go_on: Notify,
    /// Somebody stopped reading a stream before its end.
    left: Notify,
}

impl Upstream {
    fn note(&self, uri: Uri, headers: HeaderMap, body: Bytes) -> Seen {
        let seen = Seen { uri, headers, body };
        self.seen.lock().unwrap().push(seen.clone());
        seen
    }

    fn last(&self) -> Seen {
        self.seen.lock().unwrap().last().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

/// Two events, the second when the test allows it.
fn events(upstream: Arc<Upstream>) -> Response {
    let (sender, mut receiver) = mpsc::channel::<Result<&'static str, Infallible>>(1);
    tokio::spawn(async move {
        sender.send(Ok("event: a\ndata: 1\n\n")).await.unwrap();
        tokio::select! {
            () = upstream.go_on.notified() => sender.send(Ok("event: b\ndata: 2\n\n")).await.unwrap(),
            () = sender.closed() => upstream.left.notify_one(),
        }
    });
    let stream = futures::stream::poll_fn(move |context| receiver.poll_recv(context));
    ([("content-type", "text/event-stream"), ("request-id", "req_1")], Body::from_stream(stream)).into_response()
}

async fn llm(
    State(upstream): State<Arc<Upstream>>,
    Path(rest): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let seen = upstream.note(uri, headers, body);
    match rest.as_str() {
        "stream" => events(upstream),
        "refuse" => {
            let told = json!({ "type": "error", "error": { "type": "overloaded_error", "message": "busy" } });
            (StatusCode::from_u16(529).unwrap(), [("retry-after", "7")], Json(told)).into_response()
        }
        "echo" => Json(json!({ "you_sent": seen.header("x-api-key") })).into_response(),
        "elsewhere" => (StatusCode::TEMPORARY_REDIRECT, [("location", "/other/v1/stolen")]).into_response(),
        _ => Json(json!({ "bytes": seen.body.len() })).into_response(),
    }
}

async fn mcp(State(upstream): State<Arc<Upstream>>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let seen = upstream.note(uri, headers, body);
    if seen.header("authorization") != Some(&format!("Bearer {MCP_KEY}")) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let message: Value = serde_json::from_slice(&seen.body).unwrap();
    let tool = |name: &str| json!({ "name": name, "inputSchema": { "type": "object" } });
    let result = match message["method"].as_str().unwrap() {
        "initialize" => json!({
            "protocolVersion": message["params"]["protocolVersion"],
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "tracker", "version": "1" },
        }),
        "tools/list" => json!({ "tools": [tool("issue_read"), tool("issue_write"), tool("admin_read")] }),
        "tools/call" if message["params"]["name"] == "issue_read" && message["params"]["arguments"]["id"] == 0 => {
            let refused = json!({ "code": -32000, "message": format!("no issue 0 for {MCP_KEY}") });
            return Json(json!({ "jsonrpc": "2.0", "id": message["id"], "error": refused })).into_response();
        }
        "tools/call" => json!({ "content": [{ "type": "text", "text": message["params"].to_string() }] }),
        _ => return StatusCode::ACCEPTED.into_response(),
    };
    Json(json!({ "jsonrpc": "2.0", "id": message["id"], "result": result })).into_response()
}

struct Bench {
    carrier: Served,
    upstream: Arc<Upstream>,
    http: reqwest::Client,
    grant: String,
}

impl Bench {
    async fn new() -> Self {
        let upstream = Arc::new(Upstream::default());
        let router = Router::new()
            .route("/claude/v1/{*rest}", any(llm))
            .route("/other/v1/{*rest}", any(llm))
            .route("/mcp", post(mcp))
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(Arc::clone(&upstream));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });

        let providers = json!([
            { "name": "claude", "base_url": format!("{at}/claude/v1"), "default_model": "claude-a",
              "api_style": "anthropic", "api_key_env": "CLAUDE_KEY", "allowed_models": ["claude-*"] },
            { "name": "gone", "base_url": "http://127.0.0.1:1/v1", "default_model": "m", "api_key_env": "CLAUDE_KEY" },
            { "name": "other", "base_url": format!("{at}/other/v1"), "default_model": "m", "api_key_env": "CLAUDE_KEY" },
        ]);
        let servers = json!([
            { "name": "tracker", "url": format!("{at}/mcp"), "broker": "proxy", "api_key_env": "TRACKER_KEY",
              "allowed_tools": ["*_read", "*_write"] },
        ]);
        let vars = [
            ("MCP_BROKER_ENABLED", "true"),
            ("AGENT_GRANT_SIGNING_KEY", SIGNING),
            ("CLAUDE_KEY", LLM_KEY),
            ("TRACKER_KEY", MCP_KEY),
            ("LLM_INTEGRATIONS", &providers.to_string()),
            ("MCP_INTEGRATIONS", &servers.to_string()),
        ];
        let api = Api::from(Foundation::memory(&vars).unwrap(), carrier_server::plugins::all()).await;
        let carrier = serve(api.app).await;

        let hour = Duration::from_secs(3600);
        let authority = GrantAuthority::new(Some(GrantKey::Hmac(SIGNING.into())), hour, Store::memory().repository());
        let everything = || vec!["*".to_owned()];
        let grant = AgentGrant {
            run_id: "r1".into(),
            llm: [("claude".into(), vec!["claude-*".into(), "gpt-*".into()]), ("gone".into(), everything())].into(),
            mcp: [("tracker".into(), everything())].into(),
            // As a step's `mcp_access` narrows it.
            mcp_layers: [("tracker".into(), vec![vec!["issue_*".into()], vec!["*_read".into()]])].into(),
            ..AgentGrant::default()
        };
        let grant = authority.mint(grant, None).await.unwrap();
        let http = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        Self { carrier, upstream, http, grant }
    }

    fn post(&self, path: &str, body: impl Into<reqwest::Body>) -> reqwest::RequestBuilder {
        let request = self.http.post(format!("http://{}{path}", self.carrier.address));
        request.header("content-type", "application/json").header("x-api-key", &self.grant).body(body)
    }

    async fn ask(&self, path: &str) -> reqwest::Response {
        self.post(path, json!({ "model": "claude-a" }).to_string()).send().await.unwrap()
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        let message = json!({ "jsonrpc": "2.0", "id": 5, "method": method, "params": params });
        let answered = self.post("/mcp/proxy/tracker", message.to_string()).send().await.unwrap();
        assert_eq!(answered.status(), 200);
        answered.json().await.unwrap()
    }
}

#[tokio::test]
async fn events_of_a_model_arrive_as_they_are_sent() {
    let bench = Bench::new().await;
    let request = bench.post("/llm-proxy/claude/v1/stream?beta=true", json!({ "model": "claude-a" }).to_string());
    let request = request.header("anthropic-version", "2023-06-01").header("cookie", "c=1").header("x-evil", "1");
    let answered = request.send().await.unwrap();
    assert_eq!(answered.status(), 200);
    assert_eq!(answered.headers()["content-type"], "text/event-stream");
    assert_eq!(answered.headers()["request-id"], "req_1");
    let mut body = answered.bytes_stream();
    // The second event is not sent before the first was read here.
    let first = tokio::time::timeout(SOON, body.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(&first[..], b"event: a\ndata: 1\n\n");
    bench.upstream.go_on.notify_one();
    let second = tokio::time::timeout(SOON, body.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(&second[..], b"event: b\ndata: 2\n\n");
    assert!(body.next().await.is_none());

    let seen = bench.upstream.last();
    assert_eq!(seen.uri.to_string(), "/claude/v1/stream?beta=true");
    assert_eq!((seen.header("x-api-key"), seen.header("anthropic-version")), (Some(LLM_KEY), Some("2023-06-01")));
    for name in ["cookie", "x-evil", "authorization"] {
        assert_eq!(seen.header(name), None, "{name}");
    }
    assert!(!format!("{:?}", seen.headers).contains(&bench.grant));
}

#[tokio::test]
async fn an_agent_that_leaves_ends_the_request_to_the_model() {
    let bench = Bench::new().await;
    let mut body = bench.ask("/llm-proxy/claude/v1/stream").await.bytes_stream();
    body.next().await.unwrap().unwrap();
    drop(body);
    tokio::time::timeout(SOON, bench.upstream.left.notified()).await.expect("the model goes on for nobody");
}

#[tokio::test]
async fn what_a_provider_answers_gives_no_key_away() {
    let bench = Bench::new().await;
    let refused = bench.ask("/llm-proxy/claude/v1/refuse").await;
    assert_eq!((refused.status().as_u16(), &refused.headers()["retry-after"]), (529, &"7".parse().unwrap()));
    assert_eq!(refused.json::<Value>().await.unwrap()["error"]["type"], "overloaded_error");

    let echoed = bench.ask("/llm-proxy/claude/v1/echo").await.text().await.unwrap();
    assert!(echoed.contains("you_sent") && !echoed.contains(LLM_KEY), "{echoed}");

    let gone = bench.post("/llm-proxy/gone/v1/messages", json!({ "model": "m" }).to_string()).send().await.unwrap();
    assert_eq!(gone.status(), 502);
    assert_eq!(gone.json::<Value>().await.unwrap()["error"]["message"], "upstream unreachable");

    // Followed, the key would go wherever the provider points.
    let before = bench.upstream.count();
    bench.ask("/llm-proxy/claude/v1/elsewhere").await;
    assert_eq!(bench.upstream.count(), before + 1);
    assert_eq!(bench.upstream.last().uri.path(), "/claude/v1/elsewhere");
}

#[tokio::test]
async fn only_granted_models_the_provider_offers_are_asked() {
    let bench = Bench::new().await;
    for (path, model, status) in [
        ("/llm-proxy/claude/v1/messages", "claude-b", 200),
        ("/llm-proxy/claude/v1/messages", "gpt-5", 403),
        ("/llm-proxy/claude/v1/messages", "CLAUDE-b/../gpt", 403),
        ("/llm-proxy/other/v1/messages", "claude-b", 403),
        ("/llm-proxy/claude/v1/..%2F..%2Fother%2Fv1%2Fmessages", "claude-b", 400),
    ] {
        let before = bench.upstream.count();
        let answered = bench.post(path, json!({ "model": model }).to_string()).send().await.unwrap();
        assert_eq!(answered.status().as_u16(), status, "{path} {model}");
        assert_eq!(bench.upstream.count() - before, usize::from(status == 200), "{path} {model}");
    }
}

#[tokio::test]
async fn a_long_conversation_fits() {
    let bench = Bench::new().await;
    let sized = |bytes: usize| json!({ "model": "claude-a", "messages": "x".repeat(bytes) }).to_string();
    let long = sized(24 << 20);
    let length = long.len();
    let answered = bench.post("/llm-proxy/claude/v1/messages", long).send().await.unwrap();
    assert_eq!(answered.json::<Value>().await.unwrap(), json!({ "bytes": length }));
    let before = bench.upstream.count();
    // Refused while it is still being sent, so the client may see only that.
    if let Ok(answered) = bench.post("/llm-proxy/claude/v1/messages", sized(33 << 20)).send().await {
        assert_eq!(answered.status(), 413);
    }
    assert_eq!(bench.upstream.count(), before);
}

#[tokio::test]
async fn a_tool_server_shows_and_does_what_the_step_may() {
    let bench = Bench::new().await;
    let listed = bench.rpc("tools/list", json!({})).await;
    let names: Vec<_> = listed["result"]["tools"].as_array().unwrap().iter().map(|tool| &tool["name"]).collect();
    assert_eq!(names, ["issue_read"]);

    let called = bench.rpc("tools/call", json!({ "name": "issue_read", "arguments": { "id": 1 } })).await;
    assert_eq!(called["id"], 5);
    let text = called["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(serde_json::from_str::<Value>(text).unwrap()["arguments"], json!({ "id": 1 }));
    assert_eq!(bench.upstream.last().header("x-api-key"), None);

    for denied in ["issue_write", "admin_read", "Issue_read", "issue_read "] {
        let before = bench.upstream.count();
        let answer = bench.rpc("tools/call", json!({ "name": denied, "arguments": {} })).await;
        assert!(answer.get("error").is_some() || answer["result"]["isError"] == true, "{denied}: {answer}");
        assert_eq!(bench.upstream.count(), before, "{denied} reached the server");
    }

    let failed = bench.rpc("tools/call", json!({ "name": "issue_read", "arguments": { "id": 0 } })).await;
    // What the server said stays in the log of carrier.
    let told = json!({ "content": [{ "type": "text", "text": "upstream MCP call failed" }], "isError": true });
    assert_eq!(failed["result"], told);
}

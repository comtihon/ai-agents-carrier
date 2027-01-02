//! The agents plugin through the HTTP API.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request};
use carrier_auth::grants::{CallbackGrant, CallbackKind, Envelope, SignedGrant};
use carrier_core::model::Run;
use carrier_core::{json, Value};
use carrier_server::app::{App, Foundation, Plugin};
use carrier_server::plugins::agents::AgentsPlugin;
use carrier_server::plugins::Links;
use futures::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_util::sync::CancellationToken;

use crate::golden::{compare_script, NEW};
use crate::support::{Api, Reply};

const KEY: &str = "sk-unit-test-callback-signing-key-0123456789";
const RUNNERS: &str = "/api/v1/acp/runners";

fn plugin() -> Vec<Box<dyn Plugin>> {
    vec![Box::new(AgentsPlugin::new(Arc::new(Links::default())))]
}

async fn api(vars: &[(&str, &str)]) -> Api {
    Api::from(Foundation::memory(vars).unwrap(), plugin()).await
}

const DIFFERENT: &[(&str, &str, &str)] = &[
    ("lookup", "/request_ip", "the test has no socket, and so no address of the client"),
    ("approve", "/agents/0/can_share", "shown like any other agent"),
    ("runner agent", "/can_share", "shown like any other agent"),
    ("pool agent", "/system", NEW),
    ("limited agent", "/system", NEW),
    ("addon with access", "/system", NEW),
    ("proxy versions", "/auto_update/channel", NEW),
    ("proxy versions, one runner", "/auto_update/channel", NEW),
];

#[tokio::test]
async fn answers_are_those_of_the_python_app() {
    let script = include_str!("../fixtures/golden/agents.json");
    let answers = include_str!("../fixtures/golden/agents_answers.json");
    compare_script(&api(&[]).await, script, answers, DIFFERENT).await;
}

async fn send(api: &Api, method: &str, path: &str, token: Option<&str>, body: Value) -> Reply {
    let request = Request::builder().method(method).uri(path).header(header::CONTENT_TYPE, "application/json");
    let request = match token {
        Some(token) => request.header(header::AUTHORIZATION, format!("Bearer {token}")),
        None => request,
    };
    api.send(request.body(Body::from(body.to_string())).unwrap()).await
}

fn grant(run_id: &str, step_id: &str) -> CallbackGrant {
    CallbackGrant {
        envelope: Envelope { run_id: run_id.into(), ..Envelope::default() },
        step_id: step_id.into(),
        ..CallbackGrant::default()
    }
}

fn minted(grant: CallbackGrant) -> String {
    grant.mint(Some(KEY), Duration::from_secs(60)).unwrap()
}

async fn running(api: &Api, id: &str, step: &str) {
    let mut run = Run::new(id, "w", "do it");
    run.current_step = Some(step.into());
    api.app.services.run_store.create(&run).await.unwrap();
}

async fn progress(api: &Api, run_id: &str, token: Option<&str>) -> (u16, Value) {
    let path = format!("/api/v1/runs/{run_id}/agent/progress");
    let reply = send(api, "POST", &path, token, json!({ "message": "working" })).await;
    (reply.status.as_u16(), reply.json()["detail"].clone())
}

#[tokio::test]
async fn a_step_that_presented_a_grant_cannot_go_back_to_none() {
    let api = api(&[("CALLBACK_GRANT_SIGNING_KEY", KEY)]).await;
    running(&api, "r1", "one").await;
    let invalid = (401, json!("Invalid agent callback grant"));

    assert_eq!(progress(&api, "nope", None).await, (404, json!("Run not found")));
    assert_eq!(progress(&api, "r1", None).await.0, 202, "an agent too old for grants");
    let foreign = minted(grant("r2", "one"));
    assert_eq!(progress(&api, "r1", Some(&foreign)).await, invalid);
    let forged = grant("r1", "one").mint(Some("another-key-another-key-another-key"), Duration::from_secs(60)).unwrap();
    assert_eq!(progress(&api, "r1", Some(&forged)).await, invalid);
    let narrow = minted(CallbackGrant { kinds: vec![CallbackKind::Output], ..grant("r1", "one") });
    assert_eq!(progress(&api, "r1", Some(&narrow)).await, invalid);
    assert_eq!(progress(&api, "r1", None).await.0, 202, "a refused grant proves nothing");

    // Of another step: that one is protected from now on, this one is not.
    assert_eq!(progress(&api, "r1", Some(&minted(grant("r1", "two")))).await.0, 202);
    assert_eq!(progress(&api, "r1", None).await.0, 202);
    assert_eq!(progress(&api, "r1", Some(&minted(grant("r1", "one")))).await.0, 202);
    let required = (401, json!("Agent callback grant required"));
    assert_eq!(progress(&api, "r1", None).await, required);
    assert_eq!(progress(&api, "r1", Some("some-other-token")).await, required);
}

#[tokio::test]
async fn a_deployment_can_demand_grants_and_proof_of_identity() {
    for (setting, bare_grant) in [("AGENT_CALLBACK_GRANT_REQUIRED", 202), ("AGENT_IDENTITY_REQUIRED", 403)] {
        let api = api(&[("CALLBACK_GRANT_SIGNING_KEY", KEY), (setting, "true")]).await;
        running(&api, "r1", "one").await;
        assert_eq!(progress(&api, "r1", None).await, (401, json!("Agent callback grant required")), "{setting}");
        assert_eq!(progress(&api, "r1", Some(&minted(grant("r1", "one")))).await.0, bare_grant, "{setting}");
    }
}

async fn connected(api: &Api) -> (String, String) {
    connected_by(api, None, "private").await
}

/// A machine that whoever has the token `by` approved: its id and its credential.
pub async fn connected_by(api: &Api, by: Option<&str>, visibility: &str) -> (String, String) {
    let asked = json!({ "hostname": "box", "agents": ["fake"] });
    let asked = api.post(&format!("{RUNNERS}/enrollments"), asked).await.expect(201);
    let id = asked["enrollment_id"].as_str().unwrap();
    let poll = format!("{RUNNERS}/enrollments/{id}/poll");
    let poll_token = asked["poll_token"].as_str().unwrap();
    assert_eq!(send(api, "GET", &poll, Some(poll_token), Value::Null).await.expect(200)["status"], "pending");
    let approval = json!({ "code": asked["code"], "visibility": visibility });
    send(api, "POST", &format!("{RUNNERS}/enrollments/{id}/approve"), by, approval).await.expect(200);
    let polled = send(api, "GET", &poll, Some(poll_token), Value::Null).await.expect(200);
    assert_eq!(polled["status"], "approved");
    send(api, "GET", &poll, Some(poll_token), Value::Null).await.expect(410);
    (polled["runner_id"].as_str().unwrap().into(), polled["token"].as_str().unwrap().into())
}

#[tokio::test]
async fn a_machine_can_leave_by_itself() {
    let api = api(&[]).await;
    let (id, token) = connected(&api).await;
    let path = format!("{RUNNERS}/self");
    send(&api, "DELETE", &path, Some(&format!("{id}.wrong")), Value::Null).await.expect(401);
    send(&api, "DELETE", &path, Some(&token), Value::Null).await.expect(204);
    send(&api, "DELETE", &path, Some(&token), Value::Null).await.expect(401);
}

#[tokio::test]
async fn who_may_use_a_machine_can_change() {
    let api = api(&[]).await;
    let (id, _) = connected(&api).await;
    let path = format!("{RUNNERS}/{id}");
    let changed =
        api.call("PATCH", &path, Some(&json!({ "visibility": "public", "name": " Desk " }))).await.expect(200);
    assert_eq!((&changed["visibility"], &changed["name"]), (&json!("public"), &json!("Desk")));
    assert!(changed.get("secret_hash").is_none(), "the hash of the credential is shown");
    let limited = api.call("PATCH", &path, Some(&json!({ "agent_concurrency": { "fake": 2 } }))).await.expect(200);
    assert_eq!(limited["agent_concurrency"], json!({ "fake": 2 }));
    assert_eq!(limited["visibility"], "public");
}

#[tokio::test]
async fn without_runners_only_the_info_is_there() {
    let api = api(&[("ACP_RUNNERS_ENABLED", "false")]).await;
    assert_eq!(api.get(&format!("{RUNNERS}/info")).await.expect(200)["runners"], false);
    let text = api.get(&format!("{RUNNERS}/install.md")).await;
    assert!(text.headers[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/markdown"));
    let text = String::from_utf8(text.bytes).unwrap();
    assert!(!text.contains("{carrier}") && !text.contains("{where}"), "{text}");
    for reply in [api.get(RUNNERS).await, api.post(&format!("{RUNNERS}/enrollments"), json!({})).await] {
        assert_eq!(reply.expect(404)["detail"], "Runners are not enabled");
    }
}

#[tokio::test]
async fn proxies_refuse_whoever_has_no_grant() {
    let vars = [("MCP_BROKER_ENABLED", "true"), ("AGENT_GRANT_SIGNING_KEY", KEY)];
    let api = Api::from(Foundation::memory(&vars).unwrap(), carrier_server::plugins::all()).await;
    let refused = api.post("/mcp/proxy/github", json!({})).await.expect(401);
    assert_eq!(refused["detail"], "Missing or invalid Authorization header");
    api.get("/mcp/proxy/github/git-credentials").await.expect(405);
    api.post("/mcp/proxy/github/git-credentials", json!({})).await.expect(401);
    let refused = api.post("/llm-proxy/anthropic/v1/messages", json!({})).await.expect(401);
    assert_eq!(refused, json!({ "error": { "type": "authentication_error", "message": "invalid grant" } }));
}

/// The API on a real socket, which WebSockets need.
pub struct Served {
    pub address: String,
    stop: CancellationToken,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub async fn serve(app: App) -> Served {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let stop = CancellationToken::new();
    tokio::spawn(app.serve(listener, stop.clone().cancelled_owned()));
    Served { address, stop }
}

pub type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The socket, or the HTTP status it was refused with.
pub async fn dial(address: &str, path: &str, token: &str) -> Result<Socket, u16> {
    let mut request = format!("ws://{address}{RUNNERS}{path}").into_client_request().unwrap();
    request.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
    match tokio_tungstenite::connect_async(request).await {
        Ok((socket, _)) => Ok(socket),
        Err(WsError::Http(refused)) => Err(refused.status().as_u16()),
        Err(other) => panic!("{other}"),
    }
}

const HELLO: &str = r#"{"jsonrpc":"2.0","id":"register","method":"_proxy/register","params":{"agents":["fake"]}}"#;

async fn close_code(socket: &mut Socket) -> u16 {
    let wait = async {
        while let Some(Ok(message)) = socket.next().await {
            if let Message::Close(Some(frame)) = message {
                return frame.code.into();
            }
        }
        0
    };
    tokio::time::timeout(Duration::from_secs(5), wait).await.unwrap()
}

#[tokio::test]
async fn runner_sockets_tell_a_revoked_machine_from_a_busy_carrier() {
    let api = api(&[]).await;
    let (id, token) = connected(&api).await;
    let served = serve(api.app).await;
    // The status that makes a machine stop for good.
    for wrong in ["", "nonsense", &format!("{id}.wrong")] {
        assert_eq!(dial(&served.address, "/connect", wrong).await.err(), Some(403), "{wrong}");
        assert_eq!(dial(&served.address, "/connect/connections/c", wrong).await.err(), Some(403), "{wrong}");
    }

    let mut control = dial(&served.address, "/connect", &token).await.unwrap();
    control.send(Message::text(HELLO)).await.unwrap();
    let reply = loop {
        if let Message::Text(text) = control.next().await.unwrap().unwrap() {
            break serde_json::from_str::<Value>(&text).unwrap();
        }
    };
    assert_eq!((&reply["id"], &reply["result"]["runner_id"]), (&json!("register"), &json!(id)));
    control.send(Message::Ping("p".into())).await.unwrap();
    let pong = loop {
        if let Message::Pong(payload) = control.next().await.unwrap().unwrap() {
            break payload;
        }
    };
    assert_eq!(&pong[..], b"p");

    // A connection carrier did not ask for.
    let mut data = dial(&served.address, "/connect/connections/unasked", &token).await.unwrap();
    assert_eq!(close_code(&mut data).await, 4404);

    // Revoked by a person while connected.
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let gone = http.delete(format!("http://{}{RUNNERS}/{id}", served.address)).send().await.unwrap();
    assert_eq!(gone.status().as_u16(), 204);
    assert_eq!(close_code(&mut control).await, 4403);
    assert_eq!(dial(&served.address, "/connect", &token).await.err(), Some(403));
}

#[tokio::test]
async fn a_message_may_have_32_mebibytes() {
    let api = api(&[]).await;
    let (_, token) = connected(&api).await;
    let served = serve(api.app).await;
    let mut control = dial(&served.address, "/connect", &token).await.unwrap();
    // White space after a JSON document is part of the message only.
    let hello = |bytes: usize| Message::text(format!("{HELLO}{}", " ".repeat(bytes - HELLO.len())));
    control.send(hello(32 << 20)).await.unwrap();
    let answered = async {
        while !matches!(control.next().await.unwrap().unwrap(), Message::Text(text) if text.contains("runner_id")) {}
    };
    tokio::time::timeout(Duration::from_secs(20), answered).await.expect("not answered");
    // The connection may end before all of it is sent.
    let _ = control.send(hello((32 << 20) + 1)).await;
    let ended = async { while let Some(Ok(_)) = control.next().await {} };
    tokio::time::timeout(Duration::from_secs(20), ended).await.expect("the connection is still open");
}

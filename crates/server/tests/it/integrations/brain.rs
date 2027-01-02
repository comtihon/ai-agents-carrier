use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use carrier_auth::grants::{BrainGrant, DatasourceGrant, Envelope, GrantedBrain, SignedGrant};
use carrier_core::{json, Value};
use carrier_server::app::{Foundation, Plugin};
use carrier_server::plugins::chat::ChatPlugin;
use carrier_server::plugins::integrations::IntegrationsPlugin;
use carrier_server::plugins::Links;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request as Asked, ResponseTemplate};

use super::{api, deliver, hex_hmac};
use crate::chat::{calls, events, text, Outside, Script};
use crate::support::{Api, Reply};

const KEY: &str = "sk-unit-test-brain-grant-signing-key";
const WAKE: &str = "sk-unit-test-wake";

fn grant(access: GrantedBrain) -> String {
    let envelope = Envelope { run_id: "r1".into(), agent_id: "a1".into(), ..Envelope::default() };
    BrainGrant { envelope, access, ..BrainGrant::default() }.mint(Some(KEY), Duration::from_secs(60)).unwrap()
}

async fn ask(api: &Api, token: Option<&str>, method: &str) -> Reply {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } } });
    let mut request = Request::post("/mcp/brain")
        .header("host", "127.0.0.1")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    api.send(request.body(Body::from(body.to_string())).unwrap()).await
}

fn names(reply: Reply) -> Vec<String> {
    let text = String::from_utf8(reply.bytes).unwrap();
    // The answer may be an event stream.
    let json = text.lines().find_map(|line| line.strip_prefix("data: ")).unwrap_or(&text);
    let answer: Value = serde_json::from_str(json).unwrap_or_else(|e| panic!("{e}: {text}"));
    let tools = answer["result"]["tools"].as_array().unwrap_or_else(|| panic!("{answer}"));
    tools.iter().map(|tool| tool["name"].as_str().unwrap().to_owned()).collect()
}

#[tokio::test]
async fn the_memory_opens_for_a_brain_grant_and_nothing_else() {
    let vars = [("GBRAIN_URL", "http://127.0.0.1:9/mcp"), ("GBRAIN_API_KEY", "k"), ("BRAIN_GRANT_SIGNING_KEY", KEY)];
    let on = api(&vars).await;
    let other = DatasourceGrant::default().mint(Some(KEY), Duration::from_secs(60)).unwrap();
    let forged =
        BrainGrant::default().mint(Some("sk-unit-test-another-key-entirely"), Duration::from_secs(60)).unwrap();
    for token in [None, Some("k"), Some(KEY), Some(other.as_str()), Some(forged.as_str())] {
        let refused = ask(&on, token, "tools/list").await.expect(401);
        assert_eq!(refused, json!({ "detail": "Missing or invalid Authorization header" }));
    }
    let read = names(ask(&on, Some(&grant(GrantedBrain::Read)), "tools/list").await);
    let write = names(ask(&on, Some(&grant(GrantedBrain::Write)), "tools/list").await);
    assert!(read.contains(&"brain_search".to_owned()), "{read:?}");
    assert!(write.len() > read.len() && read.iter().all(|tool| write.contains(tool)), "{read:?} {write:?}");

    let off = api(&[("BRAIN_GRANT_SIGNING_KEY", KEY)]).await;
    let hidden = ask(&off, Some(&grant(GrantedBrain::Read)), "tools/list").await.expect(404);
    assert_eq!(hidden, json!({ "detail": "Not Found" }));
    let keyless = api(&vars[..2]).await;
    ask(&keyless, Some(&grant(GrantedBrain::Read)), "tools/list").await.expect(401);
}

/// gbrain, as far as a search needs it.
fn answer(request: &Asked) -> ResponseTemplate {
    let asked: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    let result = match asked["method"].as_str() {
        Some("initialize") => json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {
            "name": "gbrain", "version": "1" } }),
        Some("tools/call") => json!({ "content": [{ "type": "text", "text": "page: services/uploader" }] }),
        _ => return ResponseTemplate::new(202),
    };
    ResponseTemplate::new(200).set_body_json(json!({ "jsonrpc": "2.0", "id": asked["id"], "result": result }))
}

#[tokio::test]
async fn the_chat_reads_the_memory_and_cannot_write() {
    let gbrain = MockServer::start().await;
    Mock::given(any()).respond_with(answer).mount(&gbrain).await;
    let chat = |script: &Script, vars: Vec<(&'static str, String)>| {
        let links = Arc::new(Links::default());
        let plugins: Vec<Box<dyn Plugin>> = vec![
            // Its model is used, not one of the integrations.
            Box::new(Outside(script.clone())),
            Box::new(IntegrationsPlugin::new(Arc::clone(&links))),
            Box::new(ChatPlugin::new(Arc::default(), links)),
        ];
        async move {
            let vars = vars.iter().map(|(name, value)| (*name, value.as_str()));
            let vars: Vec<_> = vars.chain([("CHAT_ENABLED", "true")]).collect();
            Api::from(Foundation::memory(&vars).unwrap(), plugins).await
        }
    };
    let script = Script::default();
    let api = chat(&script, vec![("GBRAIN_URL", gbrain.uri()), ("GBRAIN_API_KEY", "k".into())]).await;
    let search = calls("", &[("brain_search", json!({ "query": "uploads" })), ("brain_put_page", json!({}))]);
    script.next(vec![search, text("Done")]);
    events(api.post("/api/v1/chat", json!({ "message": "who handles uploads?", "thread_id": "t" })).await);
    let results = script.results();
    assert!(results[0].contains("services/uploader"), "{results:?}");
    let offered: Vec<_> = script.last().tools.into_iter().map(|tool| tool.name).collect();
    let memory: Vec<_> = offered.iter().filter(|name| name.starts_with("brain_")).collect();
    assert_eq!(memory, ["brain_search", "brain_query", "brain_get_page", "brain_recall", "brain_list_pages"]);
    let asked = gbrain.received_requests().await.unwrap();
    let asked: Vec<Value> = asked.iter().filter_map(|request| serde_json::from_slice(&request.body).ok()).collect();
    let called: Vec<_> = asked.iter().filter(|call| call["method"] == "tools/call").collect();
    assert_eq!(called.len(), 1, "{called:?}");
    assert_eq!(called[0]["params"], json!({ "name": "search", "arguments": { "query": "uploads", "limit": 10 } }));
    let groups = api.get("/api/v1/chat/tools").await.expect(200);
    let group = groups["groups"].as_array().unwrap().iter().find(|group| group["id"] == "gbrain").unwrap();
    assert_eq!(group["tools"].as_array().unwrap().len(), 5);

    let script = Script::default();
    let without = chat(&script, Vec::new()).await;
    script.next(vec![text("Hi")]);
    events(without.post("/api/v1/chat", json!({ "message": "hi", "thread_id": "t" })).await);
    assert!(!script.last().tools.iter().any(|tool| tool.name.starts_with("brain_")));
}

#[tokio::test]
async fn a_wake_is_signed_fresh_and_used_once() {
    let gbrain = MockServer::start().await;
    Mock::given(any()).respond_with(ResponseTemplate::new(500)).mount(&gbrain).await;
    let api = api(&[("GBRAIN_URL", &gbrain.uri()), ("GBRAIN_API_KEY", "k"), ("GBRAIN_WAKE_SECRET", WAKE)]).await;
    let send = |nonce: &'static str, at: i64, secret: &'static str| {
        let (api, at) = (&api, at.to_string());
        async move {
            let signature = hex_hmac(secret, format!("{at}.{nonce}.{{}}").as_bytes());
            let headers =
                [("x-gbrain-timestamp", at.as_str()), ("x-gbrain-nonce", nonce), ("x-gbrain-signature", &signature)];
            deliver(api, "/api/v1/integrations/gbrain/wake", &headers, "{}").await
        }
    };
    let now = chrono::Utc::now().timestamp();
    send("n-000000000001", now, "sk-unit-test-other").await.expect(401);
    send("n-000000000001", now - 3600, WAKE).await.expect(401);
    send("n-000000000001", now, WAKE).await.expect(202);
    send("n-000000000001", now, WAKE).await.expect(401);
}

#[tokio::test]
async fn a_server_wide_job_is_enabled_for_chosen_brains() {
    let teams = json!({
        "Personal": { "url": "http://127.0.0.1:9/mcp", "api_key": "sk-unit-test-p" },
        "Supply": { "url": "http://localhost:9/mcp/", "api_key": "sk-unit-test-s" },
    });
    let api = api(&[("GBRAIN_TEAMS", &teams.to_string())]).await;
    let mut ids = Vec::new();
    for name in ["Personal", "Supply"] {
        let team = api.post("/api/v1/teams", json!({ "name": name })).await.expect(201);
        ids.push(team["id"].as_str().unwrap().to_owned());
    }
    let path = "/api/v1/integrations/gbrain/server-jobs";
    let before = api.get(path).await.expect(200);
    assert_eq!(before["servers"].as_array().unwrap().len(), 1, "{before}");
    assert_eq!(before["servers"][0]["brains"].as_array().unwrap().len(), 2, "{before}");
    assert!(before["jobs"].as_array().unwrap().iter().all(|job| job["brains"] == json!([])), "{before}");
    assert!(!before.to_string().contains("sk-unit-test"), "{before}");

    let chosen = json!({ "brains": [ids[1]] });
    let after = api.call("PUT", &format!("{path}/embed"), Some(&chosen)).await.expect(200);
    let embed = after["jobs"].as_array().unwrap().iter().find(|job| job["key"] == "embed").unwrap();
    assert_eq!((&embed["brains"], &embed["phases"]), (&chosen["brains"], &json!(["embed"])));
    assert_eq!(api.get(path).await.expect(200), after);

    let unknown = api.call("PUT", &format!("{path}/embed"), Some(&json!({ "brains": ["nope"] }))).await.expect(400);
    let detail = unknown["detail"].as_str().unwrap();
    assert!(detail.starts_with("unknown brains: nope (configured: "), "{detail}");
    let missing = api.call("PUT", &format!("{path}/extract"), Some(&json!({ "brains": [] }))).await.expect(404);
    assert_eq!(missing, json!({ "detail": "gbrain has no server-wide job 'extract'" }));
}

#[tokio::test]
async fn settings_of_brains_show_no_secret_and_teams_must_exist() {
    let api = api(&[("GBRAIN_URL", "http://127.0.0.1:9/mcp"), ("GBRAIN_API_KEY", "sk-unit-test-key")]).await;
    let shown = api.get("/api/v1/integrations/gbrain").await.expect(200).to_string();
    assert!(!shown.contains("sk-unit-test-key"), "{shown}");
    let listed = api.get("/api/v1/integrations/gbrain/brains").await.expect(200);
    assert_eq!(listed["can_configure"], true);
    assert_eq!(listed["brains"].as_array().unwrap().len(), 1, "{listed}");
    let missing = api.get("/api/v1/integrations/gbrain/teams/nope").await.expect(404);
    assert_eq!(missing, json!({ "detail": "Team nope not found" }));
}

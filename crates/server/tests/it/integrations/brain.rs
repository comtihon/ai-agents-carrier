use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use carrier_auth::grants::{BrainGrant, DatasourceGrant, Envelope, GrantedBrain, SignedGrant};
use carrier_core::{json, Value};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{api, deliver, hex_hmac};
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

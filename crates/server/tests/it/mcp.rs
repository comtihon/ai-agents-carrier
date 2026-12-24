//! `/mcp/datasources`: who may use it, and the protocol.

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use carrier_auth::grants::{DatasourceGrant, Envelope, SignedGrant};
use carrier_core::{json, Value};

use crate::support::{Api, Reply};

const KEY: &str = "sk-unit-test-datasources";
const LOCAL: &str = "127.0.0.1:5000";
const REMOTE: &str = "192.0.2.7:5000";

async fn rpc(api: &Api, peer: &str, bearer: Option<&str>, message: Value) -> Reply {
    let mut request = Request::post("/mcp/datasources")
        .header("host", "localhost:8000")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    if let Some(token) = bearer {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    api.send(request.body(Body::from(message.to_string())).unwrap()).await
}

fn list() -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })
}

fn grant(operations: &[&str]) -> String {
    let grants = [("shop".to_owned(), operations.iter().map(|op| (*op).to_owned()).collect())].into();
    let envelope = Envelope { run_id: "r1".into(), agent_id: "a1".into(), ..Envelope::default() };
    DatasourceGrant { envelope, grants }.mint(Some(KEY), std::time::Duration::from_secs(60)).unwrap()
}

fn names(reply: Reply) -> Vec<String> {
    let reply = reply.expect(200);
    let tools = reply["result"]["tools"].as_array().unwrap_or_else(|| panic!("{reply}"));
    tools.iter().map(|tool| tool["name"].as_str().unwrap().to_owned()).collect()
}

async fn with_source(vars: &[(&str, &str)]) -> Api {
    let api = Api::new(vars).await;
    let source = json!({ "id": "shop", "name": "Shop", "base_url": "https://shop.example.com", "operations": [
        { "name": "orders", "method": "GET", "path": "/orders" }, { "name": "refund", "method": "POST", "path": "/refund" },
    ]});
    api.post("/api/v1/datasources", source).await.expect(201);
    api
}

#[tokio::test]
async fn the_static_key_is_for_carrier_itself() {
    let api = with_source(&[("MCP_DATASOURCES_API_KEY", KEY)]).await;
    let tools = names(rpc(&api, LOCAL, Some(KEY), list()).await);
    assert_eq!(tools.len(), 2, "{tools:?}");
    for (peer, bearer) in [(REMOTE, Some(KEY)), (LOCAL, Some("wrong")), (LOCAL, Some("")), (LOCAL, None)] {
        let refused = rpc(&api, peer, bearer, list()).await.expect(401);
        assert_eq!(refused, json!({ "detail": "Missing or invalid Authorization header" }));
    }
}

#[tokio::test]
async fn a_grant_gives_what_it_names_and_no_more() {
    let api = with_source(&[("MCP_DATASOURCES_API_KEY", KEY)]).await;
    let token = grant(&["orders"]);
    let tools = names(rpc(&api, REMOTE, Some(&token), list()).await);
    assert!(tools.len() == 1 && tools[0].contains("orders"), "{tools:?}");
    let guessed = tools[0].replace("orders", "refund");
    let call =
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": guessed, "arguments": {} } });
    let refused = rpc(&api, REMOTE, Some(&token), call).await.expect(200);
    assert_eq!(refused["result"]["isError"], true);
    assert_eq!(refused["result"]["content"][0]["text"], format!("Operation not granted: {guessed}"));
    assert!(names(rpc(&api, REMOTE, Some(&grant(&[])), list()).await).is_empty());

    let forged = format!("{}x", token.trim_end_matches(char::is_alphanumeric));
    rpc(&api, REMOTE, Some(&forged), list()).await.expect(401);
}

#[tokio::test]
async fn without_a_key_it_is_as_open_as_the_rest() {
    let api = with_source(&[]).await;
    assert_eq!(names(rpc(&api, REMOTE, None, list()).await).len(), 2);
    // Signed in users elsewhere, or a key that came out empty: closed.
    let sign_in = [("OAUTH_ENABLED", "true"), ("OAUTH_ISSUER", "https://id.example.com")];
    for vars in [&sign_in[..], &[("MCP_DATASOURCES_API_KEY", " ")]] {
        rpc(&Api::new(vars).await, LOCAL, None, list()).await.expect(401);
    }
}

#[tokio::test]
async fn it_speaks_the_protocol() {
    let api = with_source(&[]).await;
    let hello =
        json!({ "jsonrpc": "2.0", "id": "x", "method": "initialize", "params": { "protocolVersion": "2025-03-26" } });
    let hello = rpc(&api, LOCAL, None, hello).await.expect(200);
    assert_eq!((&hello["id"], &hello["result"]["protocolVersion"]), (&json!("x"), &json!("2025-03-26")));
    assert_eq!(hello["result"]["serverInfo"]["name"], "datasources");
    let started = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    assert_eq!(rpc(&api, LOCAL, None, started).await.expect(202), Value::Null);
    for (message, status, code) in [
        (json!({ "jsonrpc": "2.0", "id": 1, "method": "nope" }), 200, -32601),
        (json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {} }), 200, -32602),
        (json!([list()]), 400, -32600),
        (json!({ "id": 1 }), 400, -32600),
    ] {
        assert_eq!(rpc(&api, LOCAL, None, message).await.expect(status)["error"]["code"], code);
    }
    for (name, value, status) in [
        ("host", "evil.example.com", 421),
        ("origin", "https://evil.example.com", 403),
        ("host", "localhost.evil.example", 421),
    ] {
        let mut request = Request::post("/mcp/datasources").header("content-type", "application/json");
        if name != "host" {
            request = request.header("host", "localhost");
        }
        let request = request.header(name, value).body(Body::from(list().to_string())).unwrap();
        assert_eq!(api.send(request).await.status.as_u16(), status, "{name}: {value}");
    }
}

/// The specification lets a server choose between JSON and a stream; one that
/// a client cannot read is not a choice.
#[tokio::test]
async fn the_answer_has_a_form_the_client_accepts() {
    let api = with_source(&[]).await;
    let ask = async |headers: &[(&str, &str)]| {
        let mut request =
            Request::post("/mcp/datasources").header("host", "localhost").header("content-type", "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        api.send(request.body(Body::from(list().to_string())).unwrap()).await
    };
    for accept in ["application/json, text/event-stream", "text/event-stream, application/json;q=0.9", "*/*"] {
        let reply = ask(&[("accept", accept)]).await;
        assert_eq!(reply.headers["content-type"], "application/json", "{accept}");
        assert!(!reply.headers.contains_key("mcp-session-id"), "there is no session to come back to");
        assert_eq!(names(reply).len(), 2);
    }
    let stream = ask(&[("accept", "text/event-stream")]).await;
    assert_eq!((stream.status.as_u16(), &stream.headers["content-type"]), (200, &"text/event-stream".parse().unwrap()));
    let text = String::from_utf8(stream.bytes).unwrap();
    let data = text.strip_prefix("event: message\ndata: ").and_then(|text| text.strip_suffix("\n\n")).unwrap();
    assert_eq!(serde_json::from_str::<Value>(data).unwrap()["id"], 1);

    ask(&[("accept", "text/html")]).await.expect(406);
    ask(&[("mcp-protocol-version", "2025-06-18"), ("mcp-session-id", "of-the-old-server")]).await.expect(200);
    ask(&[("mcp-protocol-version", "1999-01-01")]).await.expect(400);
    for method in ["GET", "DELETE"] {
        let request = Request::builder().method(method).uri("/mcp/datasources").header("host", "localhost");
        let reply = api.send(request.header("accept", "text/event-stream").body(Body::empty()).unwrap()).await;
        assert_eq!(reply.status.as_u16(), 405, "{method}: clients go on without a stream of their own");
    }
}

//! Behaviour of single routes that the golden script does not reach.

use axum::body::Body;
use axum::http::Request;
use carrier_core::{json, Value};
use carrier_net::jws;

use crate::support::{Api, Reply};

fn gate(id: &str, extra: Value) -> Value {
    let mut workflow = json!({
        "id": id, "name": id, "steps": [{ "id": "ask", "type": "human_approval", "message": "Go?" }],
    });
    for (key, value) in extra.as_object().unwrap() {
        workflow[key] = value.clone();
    }
    workflow
}

#[tokio::test]
async fn a_bad_definition_is_refused_and_not_stored() {
    let api = Api::new(&[]).await;
    let bad = json!({ "id": "bad", "name": "Bad", "steps": [{ "id": "a", "type": "no_such_type" }] });
    let refused = api.post("/api/v1/workflows", bad).await.expect(422);
    assert!(refused["detail"].as_str().unwrap().contains("no_such_type"), "{refused}");
    api.get("/api/v1/workflows/bad").await.expect(404);
}

#[tokio::test]
async fn an_update_keeps_the_settings_it_does_not_mention() {
    let api = Api::new(&[]).await;
    let kept = json!({
        "use_meta_llm": false, "fail_on_quota": false, "use_storage": true, "brain_access": "write",
        "brain_write_prefixes": ["/kb/notes", "kb/notes/", " "], "description": "Old", "managed_by": "someone",
    });
    let created = api.post("/api/v1/workflows", gate("wf", kept)).await.expect(201);
    assert_eq!(created["brain_write_prefixes"], json!(["kb/notes/"]));
    // A client cannot claim that something else manages the workflow.
    assert_eq!(created["managed_by"], Value::Null);
    let created = api.get("/api/v1/workflows/wf").await.expect(200);
    let updated = api.call("PUT", "/api/v1/workflows/wf", Some(&gate("wf", json!({})))).await.expect(200);
    for field in ["use_meta_llm", "fail_on_quota", "use_storage", "brain_access", "brain_write_prefixes", "created_at"]
    {
        assert_eq!(updated[field], created[field], "{field}");
    }
    assert_eq!(updated["description"], "");
}

async fn hook(api: &Api, id: &str, headers: &[(&str, &str)], body: &str) -> Reply {
    let mut request = Request::post(format!("/api/v1/webhooks/{id}"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    api.send(request.body(Body::from(body.to_owned())).unwrap()).await
}

fn signature(secret: &str, body: &str) -> String {
    let tag = jws::hmac_sha256(secret.as_bytes(), body.as_bytes());
    let tag: String = tag.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("sha256={tag}")
}

#[tokio::test]
async fn a_webhook_starts_a_run_for_whoever_proves_itself() {
    const SECRET: &str = "sk-unit-test-hook";
    let api = Api::new(&[("WEBHOOK_SECRET", SECRET)]).await;
    let trigger = |id: &str, config: Value| {
        let mut step = json!({ "id": "hook", "type": "http" });
        for (key, value) in config.as_object().unwrap() {
            step[key] = value.clone();
        }
        let ask = json!({ "id": "ask", "type": "human_approval", "message": "Go?" });
        json!({ "id": id, "name": id, "steps": [step, ask] })
    };
    for (id, config) in [
        ("signed", json!({})),
        ("own", json!({ "webhook_secret": "sk-unit-test-own", "signature_header": "X-Hub-Signature-256" })),
        ("bearer", json!({ "auth_mode": "bearer", "bearer_token": "sk-unit-test-token" })),
        ("tokenless", json!({ "auth_mode": "bearer" })),
        ("any", json!({ "auth_mode": "any", "bearer_token": "sk-unit-test-token" })),
    ] {
        api.post("/api/v1/workflows", trigger(id, config)).await.expect(201);
    }
    let body = r#"{"request": "deploy", "sha": "abc"}"#;
    let (shared, own) = (signature(SECRET, body), signature("sk-unit-test-own", body));
    let token = "Bearer sk-unit-test-token";
    for (id, header, value, status) in [
        ("signed", "x-webhook-signature", shared.as_str(), 202),
        ("signed", "x-webhook-signature", own.as_str(), 403),
        ("signed", "authorization", token, 403),
        ("own", "x-hub-signature-256", own.as_str(), 202),
        ("own", "x-webhook-signature", own.as_str(), 403),
        ("bearer", "authorization", token, 202),
        ("bearer", "authorization", "Bearer nope", 403),
        ("tokenless", "authorization", token, 503),
        ("any", "x-webhook-signature", shared.as_str(), 202),
        ("any", "authorization", token, 202),
        ("any", "x-other", "x", 403),
        ("nope", "authorization", token, 404),
    ] {
        let reply = hook(&api, id, &[(header, value)], body).await;
        assert_eq!(reply.status.as_u16(), status, "{id} {header}: {}", reply.json());
    }
    let started = hook(&api, "signed", &[("x-webhook-signature", &shared)], body).await.expect(202);
    assert_eq!((&started["workflow_id"], &started["status"]), (&json!("signed"), &json!("running")));
    let run = format!("/api/v1/workflows/runs/{}", started["run_id"].as_str().unwrap());
    let run = api.until(&run, "/status", "waiting_approval").await;
    assert_eq!(run["user_request"], "deploy");
    assert_eq!(run["intermediate_outputs"]["trigger_payload"], json!({ "request": "deploy", "sha": "abc" }));

    // Disabled is only told to somebody who may start it.
    let mut off = trigger("signed", json!({}));
    off["enabled"] = json!(false);
    api.call("PUT", "/api/v1/workflows/signed", Some(&off)).await.expect(200);
    hook(&api, "signed", &[], body).await.expect(403);
    hook(&api, "signed", &[("x-webhook-signature", &shared)], body).await.expect(409);
}

/// The setting that is wrong may be the token, and the sender is a stranger.
#[tokio::test]
async fn a_webhook_does_not_quote_its_wrong_setting() {
    let api = Api::new(&[]).await;
    let step = json!({ "id": "hook", "type": "http", "auth_mode": "unit-test-token" });
    let workflow = serde_json::from_value(json!({ "id": "w", "name": "w", "steps": [step] })).unwrap();
    api.app.services.stored_workflows.put(&workflow).await.unwrap();
    let refused = hook(&api, "w", &[("authorization", "Bearer x")], "{}").await.expect(503);
    assert_eq!(refused, json!({ "detail": "The http trigger step 'hook' is not configured correctly" }));
}

#[tokio::test]
async fn an_uploaded_specification_becomes_operations() {
    let api = Api::new(&[]).await;
    let spec = json!({
        "openapi": "3.0.0", "info": { "title": "Shop", "version": "1" }, "servers": [{ "url": "https://shop.example.com" }],
        "paths": { "/orders": { "get": { "operationId": "orders", "responses": { "200": { "description": "ok" } } } } },
    });
    let upload = |field: &str, content: String| {
        let body = format!(
            "--X\r\ncontent-disposition: form-data; name=\"kind\"\r\n\r\nhttp\r\n--X\r\ncontent-disposition: form-data; \
             name=\"{field}\"; filename=\"shop.json\"\r\n\r\n{content}\r\n--X--\r\n"
        );
        Request::post("/api/v1/datasources/schema/upload")
            .header("content-type", "multipart/form-data; boundary=X")
            .body(Body::from(body))
            .unwrap()
    };
    let parsed = api.send(upload("file", spec.to_string())).await.expect(200);
    assert_eq!(parsed["operations"][0]["name"], "orders", "{parsed}");
    let missing = api.send(upload("other", spec.to_string())).await.expect(422);
    assert_eq!(missing["detail"][0]["loc"], json!(["body", "file"]));
    for size in [8 * 1024 * 1024 + 1, 17 * 1024 * 1024] {
        let refused = api.send(upload("file", " ".repeat(size))).await.expect(413);
        assert_eq!(refused, json!({ "detail": "Specification is larger than 8 MB" }));
    }
}

/// A value too large for the run document lives in a file of the run.
#[tokio::test]
async fn a_large_output_is_shown_and_downloaded() {
    let api = Api::new(&[("STEP_OUTPUT_INLINE_MAX_BYTES", "1024"), ("WEBHOOK_SECRET", "sk-unit-test-hook")]).await;
    let steps = json!([
        { "id": "hook", "type": "http" },
        { "id": "ask", "type": "human_approval", "message": "Go?" },
    ]);
    api.post("/api/v1/workflows", json!({ "id": "big", "name": "Big", "steps": steps })).await.expect(201);
    let body = json!({ "request": "go", "text": "x".repeat(5000) }).to_string();
    let signed = signature("sk-unit-test-hook", &body);
    let started = hook(&api, "big", &[("x-webhook-signature", &signed)], &body).await.expect(202);
    let id = started["run_id"].as_str().unwrap();
    let run = api.until(&format!("/api/v1/workflows/runs/{id}"), "/status", "waiting_approval").await;
    assert_eq!(run["steps"][0]["output"]["trigger_payload"]["text"].as_str().unwrap().len(), 5000, "{run}");

    let listed = api.get(&format!("/api/v1/runs/{id}/outputs")).await.expect(200);
    let file = &listed["outputs"][0];
    assert_eq!(file["fields"][0]["field"], "trigger_payload", "{listed}");
    let path = format!("/api/v1{}", file["download_url"].as_str().unwrap());
    let download = api.get(&path).await;
    assert_eq!(download.headers["content-type"], "text/markdown; charset=utf-8");
    assert!(download.headers["content-disposition"].to_str().unwrap().contains(file["name"].as_str().unwrap()));
    let value = api.get(&format!("{path}?field=trigger_payload")).await.expect(200);
    assert_eq!(value["request"], "go");
    api.get(&format!("{path}?field=nope")).await.expect(404);
    api.get(&format!("/api/v1/runs/{id}/outputs/other.md")).await.expect(404);
}

/// What clients call that never existed keeps answering 404.
#[tokio::test]
async fn unknown_run_actions_stay_unknown() {
    let api = Api::new(&[]).await;
    for (method, path) in [
        ("POST", "/api/v1/workflows/runs/r1/resume"),
        ("POST", "/api/v1/workflows/runs/r1/gates/g1/reject"),
        ("GET", "/api/v1/runs/r1/data.zip"),
    ] {
        assert_eq!(api.call(method, path, None).await.expect(404), json!({ "detail": "Not Found" }), "{path}");
    }
}

#[tokio::test]
async fn cors_admits_the_listed_origins_only() {
    let api = Api::new(&[("ALLOWED_ORIGINS", "[\"https://app.example.com\"]")]).await;
    for (origin, admitted) in [("https://app.example.com", true), ("https://evil.example.com", false)] {
        let request = Request::options("/api/v1/workflows")
            .header("origin", origin)
            .header("access-control-request-method", "PUT")
            .header("access-control-request-headers", "authorization")
            .body(Body::empty())
            .unwrap();
        let reply = api.send(request).await;
        assert_eq!(reply.headers.get("access-control-allow-origin").is_some(), admitted, "{origin}");
    }
}

#[tokio::test]
async fn a_bad_body_is_told_everything_that_is_wrong_with_it() {
    let foundation = carrier_server::app::Foundation::memory(&[("CHAT_ENABLED", "true")]).unwrap();
    let api = Api::from(foundation, carrier_server::plugins::all()).await;
    let refused = api.post("/api/v1/chat/resume", json!({ "answers": { "0": 1 } })).await.expect(422);
    let places: Vec<&Value> = refused["detail"].as_array().unwrap().iter().map(|error| &error["loc"]).collect();
    assert_eq!(places, [&json!(["body", "answers", "0"]), &json!(["body", "thread_id"])]);
}

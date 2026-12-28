//! Connected apps through the HTTP API.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request};
use base64::Engine;
use carrier_core::model::Run;
use carrier_core::{json, Value};
use carrier_server::app::{Foundation, Plugin};
use carrier_server::plugins::agents::AgentsPlugin;
use carrier_server::plugins::apps::AppsPlugin;
use carrier_server::plugins::Links;
use carrier_workflow::outputs::Origin;

use crate::support::{Api, Reply};

const APPS: &str = "/api/v1/apps";

async fn api_with(vars: &[(&str, &str)]) -> Api {
    let links = Arc::new(Links::default());
    let plugins: Vec<Box<dyn Plugin>> =
        vec![Box::new(AgentsPlugin::new(Arc::clone(&links))), Box::new(AppsPlugin::new(links))];
    Api::from(Foundation::memory(vars).unwrap(), plugins).await
}

/// With a machine that offers `claude`; the id of its agent.
async fn api() -> (Api, String) {
    let api = api_with(&[("UI_BASE_URL", "https://ui.test/"), ("BASE_URL", "https://carrier.test")]).await;
    let runners = "/api/v1/acp/runners/enrollments";
    let asked = api.post(runners, json!({ "hostname": "box", "agents": ["claude"] })).await.expect(201);
    let approve = format!("{runners}/{}/approve", asked["enrollment_id"].as_str().unwrap());
    let approved = api.post(&approve, json!({ "code": asked["code"] })).await.expect(200);
    (api, approved["agents"][0]["id"].as_str().unwrap().to_owned())
}

async fn send(api: &Api, method: &str, path: &str, token: &str, body: Value) -> Reply {
    let request = Request::builder().method(method).uri(format!("{APPS}{path}"));
    let request = request
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    api.send(request.body(Body::from(body.to_string())).unwrap()).await
}

fn about() -> Value {
    json!({ "kind": "immich", "name": "Home photos", "url": "https://photos.test", "version": "v4" })
}

/// The id and the token of an approved app.
async fn connected(api: &Api, agent: &str) -> (String, String) {
    let asked = api.post(&format!("{APPS}/connections"), about()).await.expect(201);
    let path = format!("/connections/{}", asked["connection_id"].as_str().unwrap());
    let approve = json!({ "code": asked["code"], "agents": [agent] });
    api.post(&format!("{APPS}{path}/approve"), approve).await.expect(200);
    let given = send(api, "GET", &format!("{path}/poll"), asked["poll_token"].as_str().unwrap(), Value::Null).await;
    let given = given.expect(200);
    (given["app_id"].as_str().unwrap().into(), given["token"].as_str().unwrap().into())
}

#[tokio::test]
async fn an_app_gets_its_credential_once_and_only_when_approved() {
    let (api, agent) = api().await;
    let asked = api.post(&format!("{APPS}/connections"), about()).await.expect(201);
    let id = asked["connection_id"].as_str().unwrap();
    let code = asked["code"].as_str().unwrap();
    let poll_token = asked["poll_token"].as_str().unwrap();
    assert_eq!(asked["approve_url"], format!("https://ui.test/#connect-app={id}.{code}"));

    let poll = format!("/connections/{id}/poll");
    assert_eq!(send(&api, "GET", &poll, poll_token, Value::Null).await.expect(200)["status"], "pending");
    send(&api, "GET", &poll, code, Value::Null).await.expect(404);

    let lookup = format!("{APPS}/connections/lookup");
    let shown = api.post(&lookup, json!({ "id": id, "code": code })).await.expect(200);
    assert_eq!((&shown["name"], &shown["url"]), (&json!("Home photos"), &json!("https://photos.test")));
    assert!(!shown.to_string().contains(poll_token) && !shown.to_string().contains("hash"));
    api.post(&lookup, json!({ "id": id, "code": "x" })).await.expect(404);

    let approve = format!("{APPS}/connections/{id}/approve");
    api.post(&approve, json!({ "code": "x", "agents": [agent] })).await.expect(404);
    api.post(&approve, json!({ "code": code, "agents": [] })).await.expect(400);
    api.post(&approve, json!({ "code": code, "agents": ["nobody"] })).await.expect(404);
    api.post("/api/v1/agents", json!({ "id": "plain", "name": "Plain" })).await.expect(201);
    api.post(&approve, json!({ "code": code, "agents": ["plain"] })).await.expect(400);
    let app = api.post(&approve, json!({ "code": code, "agents": [agent] })).await.expect(200);
    assert_eq!(app["connected"], false);
    api.post(&approve, json!({ "code": code, "agents": [agent] })).await.expect(404);

    let given = send(&api, "GET", &poll, poll_token, Value::Null).await.expect(200);
    assert_eq!((&given["status"], &given["app_id"]), (&json!("approved"), &app["id"]));
    send(&api, "GET", &poll, poll_token, Value::Null).await.expect(404);

    let token = given["token"].as_str().unwrap();
    let me = send(&api, "GET", "/self", token, Value::Null).await.expect(200);
    let ids = |list: &Value| list.as_array().unwrap().iter().map(|one| one["id"].clone()).collect::<Vec<_>>();
    let app_id = app["id"].as_str().unwrap();
    assert_eq!(ids(&me["agents"]), [json!(format!("{app_id}-{agent}"))]);
    assert_eq!(ids(&me["workflows"]), [json!(format!("{app_id}-photo")), json!(format!("{app_id}-chat"))]);
    assert_eq!(me["agents"][0]["online"], false);
    let listed = api.get(APPS).await.expect(200).to_string();
    assert!(!listed.contains(token.split_once('.').unwrap().1) && !listed.contains("hash"), "{listed}");
}

#[tokio::test]
async fn a_denied_app_gets_nothing() {
    let (api, agent) = api().await;
    let asked = api.post(&format!("{APPS}/connections"), about()).await.expect(201);
    let path = format!("/connections/{}", asked["connection_id"].as_str().unwrap());
    api.post(&format!("{APPS}{path}/deny"), json!({ "code": asked["code"] })).await.expect(200);
    let polled = send(&api, "GET", &format!("{path}/poll"), asked["poll_token"].as_str().unwrap(), Value::Null).await;
    assert_eq!(polled.expect(200), json!({ "status": "denied" }));
    let approve = json!({ "code": asked["code"], "agents": [agent] });
    api.post(&format!("{APPS}{path}/approve"), approve).await.expect(404);
    assert_eq!(api.get(APPS).await.expect(200), json!([]));
}

#[tokio::test]
async fn an_app_must_say_something_carrier_can_show() {
    let (api, _) = api().await;
    let connections = format!("{APPS}/connections");
    api.post(&connections, json!({ "kind": "other" })).await.expect(400);
    api.post(&connections, json!({ "kind": "immich", "url": "javascript:alert(1)" })).await.expect(400);
    let without_ui = api_with(&[]).await;
    without_ui.post(&connections, about()).await.expect(503);
}

#[tokio::test]
async fn a_connection_key_works_once() {
    let (api, agent) = api().await;
    let made = api.post(&format!("{APPS}/keys"), json!({ "kind": "immich", "agents": [agent] })).await.expect(201);
    assert_eq!(made["app"]["connected"], false);
    let key = made["key"].as_str().unwrap().strip_prefix("carrier_").unwrap();
    let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(key).unwrap();
    let key: Value = serde_json::from_slice(&key).unwrap();
    assert_eq!(key["url"], "https://carrier.test");

    let redeem = |key: &str| {
        let mut body = about();
        body["key"] = key.into();
        body
    };
    let path = format!("{APPS}/connections/redeem");
    let id = made["app"]["id"].as_str().unwrap();
    api.post(&path, redeem(&format!("{id}.wrong"))).await.expect(401);
    let given = api.post(&path, redeem(key["key"].as_str().unwrap())).await.expect(200);
    api.post(&path, redeem(key["key"].as_str().unwrap())).await.expect(401);
    let me = send(&api, "GET", "/self", given["token"].as_str().unwrap(), Value::Null).await.expect(200);
    assert_eq!((&me["id"], &me["name"]), (&json!(id), &json!("Home photos")));
    // The key itself is no credential.
    send(&api, "GET", "/self", key["key"].as_str().unwrap(), Value::Null).await.expect(401);
}

#[tokio::test]
async fn a_new_credential_replaces_the_old_one_when_it_is_used() {
    let (api, agent) = api().await;
    let (_, old) = connected(&api, &agent).await;
    let new = send(&api, "POST", "/self/rotate", &old, Value::Null).await.expect(200);
    let new = new["token"].as_str().unwrap();
    send(&api, "GET", "/self", &old, Value::Null).await.expect(200);
    send(&api, "GET", "/self", new, Value::Null).await.expect(200);
    send(&api, "GET", "/self", &old, Value::Null).await.expect(401);
}

#[tokio::test]
async fn an_app_starts_only_what_it_may_and_sees_only_its_own_runs() {
    let (api, agent) = api().await;
    let (id, token) = connected(&api, &agent).await;
    let (_, other) = connected(&api, &agent).await;
    let steps = json!([{ "id": "s", "type": "claude-agent", "agent_id": agent }]);
    api.post("/api/v1/workflows", json!({ "id": "mine", "name": "Mine", "steps": steps })).await.expect(201);

    let start = |order: Value| send(&api, "POST", "/self/runs", &token, order);
    start(json!({ "workflow_id": "mine" })).await.expect(403);
    let chat = format!("{id}-chat");
    start(json!({ "workflow_id": chat, "agent_id": agent })).await.expect(403);
    start(json!({ "workflow_id": chat, "images": [{ "mime": "text/html", "data": "aGk=" }] })).await.expect(400);

    let own = format!("{id}-{agent}");
    let image = json!({ "mime": "image/png", "data": "aGk=" });
    let order = json!({
        "workflow_id": chat, "agent_id": own, "model": "opus", "title": "Hello", "images": [image],
        "input": { "prompt": "hi", "images": [{ "file": "of-someone-else", "mime": "image/png" }] },
    });
    let run = start(order).await.expect(202)["run_id"].as_str().unwrap().to_owned();
    let stored = api.app.services.run_store.get(&run).await.unwrap().unwrap();
    let step = &stored.workflow_definition.as_ref().unwrap()["steps"][0];
    assert_eq!((&step["agent_id"], &step["model"]), (&json!(own), &json!("opus")));
    let images = stored.state["input"]["images"].as_array().unwrap();
    assert!(images.len() == 1 && images[0]["file"] != "of-someone-else", "{images:?}");
    assert!(!json!(stored).to_string().contains("aGk="), "the picture is in the run");

    let path = format!("/self/runs/{run}");
    let shown = send(&api, "GET", &path, &token, Value::Null).await.expect(200);
    assert_eq!((&shown["finished"], &shown["output"]), (&json!(false), &Value::Null));
    send(&api, "GET", &path, &other, Value::Null).await.expect(404);
    send(&api, "DELETE", &path, &other, Value::Null).await.expect(404);
    api.app.services.run_store.create(&Run::new("r1", "mine", "")).await.unwrap();
    send(&api, "GET", "/self/runs/r1", &token, Value::Null).await.expect(404);
    send(&api, "DELETE", &path, &token, Value::Null).await.expect(204);
    let shown = send(&api, "GET", &path, &token, Value::Null).await.expect(200);
    assert_eq!(shown["finished"], true);

    // Its admin lets it use another workflow.
    let workflows = json!({ "workflows": [chat, "mine"] });
    let changed = api.call("PATCH", &format!("{APPS}/{id}"), Some(&workflows)).await.expect(200);
    assert_eq!((&changed["workflows"][1], &changed["agents"][0]), (&json!("mine"), &json!(own)));
    api.call("PATCH", &format!("{APPS}/{id}"), Some(&json!({ "agents": ["nobody"] }))).await.expect(404);
    let run = start(json!({ "workflow_id": "mine" })).await.expect(202);
    send(&api, "DELETE", &format!("/self/runs/{}", run["run_id"].as_str().unwrap()), &token, Value::Null).await;
}

#[tokio::test]
async fn an_app_shows_what_the_steps_of_a_run_wrote() {
    let (api, agent) = api().await;
    let (id, token) = connected(&api, &agent).await;
    let mut run = Run::new(format!("{id}-1"), format!("{id}-chat"), "hi");
    run.status = carrier_core::model::RunStatus::Completed;
    let long = "Hello ".repeat(1000);
    let origin = |run_id| Origin { run_id, step_id: "answer", step_type: "agent", visit: 1 };
    let wrote = |value: Value| json!({ "reply": value }).as_object().cloned().unwrap();
    let outputs = &api.app.services.outputs;
    let own = outputs.offload(origin(&run.id), wrote(json!(long))).await.unwrap()["reply"].clone();
    let other = outputs.offload(origin("someone-elses"), wrote(json!(long))).await.unwrap()["reply"].clone();
    assert_eq!((&own["__ref__"], &other["__ref__"]), (&json!(true), &json!(true)));
    let state = json!({
        "request": "hi", "input": { "prompt": "secret" }, "_x": 1, "reply": own, "actions": [], "made_up": other,
    });
    run.state = state.as_object().cloned().unwrap();
    api.app.services.run_store.create(&run).await.unwrap();
    let shown = send(&api, "GET", &format!("/self/runs/{id}-1?wait=20"), &token, Value::Null).await.expect(200);
    assert_eq!((&shown["finished"], &shown["error"]), (&json!(true), &Value::Null));
    assert_eq!(shown["output"], json!({ "reply": long, "actions": [], "made_up": other }));
}

#[tokio::test]
async fn disconnecting_takes_everything_made_for_the_app() {
    let (api, agent) = api().await;
    let (id, token) = connected(&api, &agent).await;
    let (second, _) = connected(&api, &agent).await;
    send(&api, "DELETE", "/self", &token, Value::Null).await.expect(204);
    send(&api, "GET", "/self", &token, Value::Null).await.expect(401);
    let gone = |api: &Api, id: &str| {
        let paths = [format!("/api/v1/workflows/{id}-chat"), format!("/api/v1/agents/{id}-{agent}")];
        let api = api.app.router();
        async move {
            for path in paths {
                let request = Request::builder().uri(&path).body(Body::empty()).unwrap();
                let reply = tower::ServiceExt::oneshot(api.clone(), request).await.unwrap();
                assert_eq!(reply.status(), 404, "{path}");
            }
        }
    };
    gone(&api, &id).await;
    api.call("DELETE", &format!("{APPS}/{second}"), None).await.expect(204);
    gone(&api, &second).await;
    api.get(&format!("/api/v1/agents/{agent}")).await.expect(200);
    api.call("DELETE", &format!("{APPS}/{second}"), None).await.expect(404);
}

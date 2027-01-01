use std::sync::Arc;
use std::time::Duration;

use carrier_auth::directory::User;
use carrier_core::interrupt::Decision;
use carrier_core::model::{ApprovalLevel, Caller};
use carrier_core::{json, Value};
use carrier_server::app::Foundation;
use carrier_server::plugins::integrations::Endpoints;

use super::{deliver, gated, hex_hmac, plugins, save, Chat};
use crate::approvers::{asks_twice, occupy};
use crate::support::{Api, Reply};

const SECRET: &str = "sk-unit-test-slack";

async fn with_chat() -> (Api, Arc<Chat>) {
    let chat = Arc::new(Chat::default());
    let endpoints = Endpoints { chat: Some(chat.clone()), ..Endpoints::default() };
    let foundation = Foundation::memory(&[("SLACK_SIGNING_SECRET", SECRET)]).unwrap();
    (Api::from(foundation, plugins(endpoints)).await, chat)
}

async fn send_at(api: &Api, route: &str, body: &str, at: i64) -> Reply {
    let at = at.to_string();
    let signature = format!("v0={}", hex_hmac(SECRET, format!("v0:{at}:{body}").as_bytes()));
    let headers = [("x-slack-request-timestamp", at.as_str()), ("x-slack-signature", signature.as_str())];
    deliver(api, &format!("/api/v1/callbacks/slack/{route}"), &headers, body.to_owned()).await
}

async fn send(api: &Api, route: &str, body: &str) -> Reply {
    send_at(api, route, body, chrono::Utc::now().timestamp()).await
}

fn click(action: &str, run: &str) -> String {
    let payload = json!({
        "type": "block_actions", "user": { "id": "U1", "name": "ada" }, "channel": { "id": "C1" },
        "message": { "ts": "1700.1", "blocks": [] }, "actions": [{ "action_id": action, "value": run }],
    });
    url::form_urlencoded::Serializer::new(String::new()).append_pair("payload", &payload.to_string()).finish()
}

/// Start `id` and wait for its question.
async fn asking(api: &Api, id: &str) -> (String, String) {
    save(api, gated(id, None)).await;
    let started = api.post("/api/v1/workflows/runs", json!({ "workflow_id": id, "user_request": "x" })).await;
    assert!(started.status.is_success(), "{}", started.json());
    let run = started.json()["id"].as_str().unwrap().to_owned();
    let path = format!("/api/v1/workflows/runs/{run}");
    api.until(&path, "/status", "waiting_approval").await;
    (run, path)
}

#[tokio::test]
async fn a_button_approves_the_run_and_says_so_in_its_thread() {
    let (api, chat) = with_chat().await;
    let (run, path) = asking(&api, "release").await;
    send(&api, "interactive", &click("approve", &run)).await.expect(200);
    api.until(&path, "/status", "completed").await;
    let posted = chat.0.lock().unwrap().clone();
    let (channel, thread, body) = posted.last().unwrap();
    assert_eq!((channel.as_str(), thread.as_deref()), ("C1", Some("1700.1")));
    assert!(body["text"].as_str().unwrap().contains("ada"), "{body}");
    let stored = api.app.services.run_store.get(&run).await.unwrap().unwrap();
    let stored = serde_json::to_value(stored).unwrap().to_string();
    assert!(stored.contains("\"U1\"") && stored.contains("slack"), "{stored}");
    // Slack signed it, but nobody asked which user of carrier it was.
    assert!(!stored.contains("\"verified\":true"), "{stored}");
}

#[tokio::test]
async fn a_button_approves_what_takes_a_login_for_a_user_and_the_request_it_showed() {
    let (api, chat) = with_chat().await;
    let mut workflow = gated("guarded", None);
    workflow["steps"][0]["login_required"] = json!(true);
    save(&api, workflow).await;
    let started = api.post("/api/v1/workflows/runs", json!({ "workflow_id": "guarded", "user_request": "x" })).await;
    let run = started.expect(200)["id"].as_str().unwrap().to_owned();
    let path = format!("/api/v1/workflows/runs/{run}");
    let shown = api.until(&path, "/status", "waiting_approval").await;
    let button = format!("{run}#{}", shown["approval_request"].as_str().unwrap());
    let press = async |value: &str, count: usize| {
        let before = chat.0.lock().unwrap().len();
        send(&api, "interactive", &click("approve", value)).await.expect(200);
        said(&chat, before, count).await.pop().unwrap()
    };
    let unknown = press(&button, 1).await;
    assert!(unknown.contains("does not know you by your Slack email"), "{unknown}");
    let ada = User { sub: "ada".into(), email: Some("ada@example.com".into()), ..User::default() };
    api.app.services.store.repository::<User>().put(&ada).await.unwrap();
    let old = [(run.clone(), "does not say which request"), (format!("{run}#before"), "not what the run asks now")];
    for (button, why) in old {
        let refused = press(&button, 2).await;
        assert!(refused.contains(why), "{refused}");
    }
    assert_eq!(api.get(&path).await.expect(200)["status"], "waiting_approval");
    press(&button, 1).await;
    let done = api.until(&path, "/status", "completed").await;
    assert_eq!(done["intermediate_outputs"]["approval_history"][0]["verified"], true);
}

/// Once somebody is limited, a click counts for the user of carrier behind it.
#[tokio::test]
async fn a_button_decides_only_what_its_user_may() {
    let (api, chat) = with_chat().await;
    let users = api.app.services.store.repository::<User>();
    let (run, path) = asking(&api, "release").await;
    let limited = |level: ApprovalLevel, email: &str| User {
        sub: "ada".into(),
        email: Some(email.into()),
        approvals: Some(level),
        ..User::default()
    };
    for user in [limited(ApprovalLevel::None, "ada@example.com"), limited(ApprovalLevel::Team, "else@example.com")] {
        users.put(&user).await.unwrap();
        let before = chat.0.lock().unwrap().len();
        send(&api, "interactive", &click("approve", &run)).await.expect(200);
        for _ in 0..500 {
            if chat.0.lock().unwrap().len() > before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let said = chat.0.lock().unwrap().last().unwrap().2["text"].as_str().unwrap().to_owned();
        assert!(said.starts_with("<@U1> ") && !said.contains("pproved by"), "{said}");
        assert_eq!(api.get(&path).await.expect(200)["status"], "waiting_approval");
        api.get(&format!("/api/v1/callbacks/{run}/approve")).await.expect(403);
    }
    let other = User { sub: "bob".into(), approvals: Some(ApprovalLevel::None), ..User::default() };
    users.put(&other).await.unwrap();
    users.put(&limited(ApprovalLevel::All, "ada@example.com")).await.unwrap();
    send(&api, "interactive", &click("approve", &run)).await.expect(200);
    api.until(&path, "/status", "completed").await;
}

/// A run that waits for two approvals at once, of which `ada`, who clicks,
/// may answer the first. Nobody lets it go on when one is given.
async fn asking_twice(api: &Api) -> (String, String) {
    let ada = User {
        sub: "ada".into(),
        email: Some("ada@example.com".into()),
        approvals: Some(ApprovalLevel::Personal),
        ..User::default()
    };
    api.app.services.store.repository::<User>().put(&ada).await.unwrap();
    save(api, asks_twice("two", "ada")).await;
    let started = api.post("/api/v1/workflows/runs", json!({ "workflow_id": "two", "user_request": "x" })).await;
    let run = started.expect(200)["id"].as_str().unwrap().to_owned();
    let path = format!("/api/v1/workflows/runs/{run}");
    api.until(&path, "/status", "waiting_approval").await;
    occupy(&*api.app.services.store.leases(), "two").await;
    (run, path)
}

/// The next `count` messages after those `before`.
async fn said(chat: &Chat, before: usize, count: usize) -> Vec<String> {
    for _ in 0..500 {
        let posted = chat.0.lock().unwrap().clone();
        if posted.len() >= before + count {
            return posted[before..].iter().map(|(_, _, body)| body["text"].as_str().unwrap().to_owned()).collect();
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("{:?}", chat.0.lock().unwrap());
}

/// `b` still waits for somebody, whose answer ends the run.
async fn second_is_open(api: &Api, run: &str, path: &str) {
    api.post(&format!("{path}/approve"), json!({})).await.expect(200);
    api.app.services.store.leases().release("workflow:two", "other").await.unwrap();
    let done = api.until(path, "/status", "completed").await;
    let history = done["intermediate_outputs"]["approval_history"].to_string();
    assert!(!history.contains("slack"), "{run}: {history}");
}

#[tokio::test]
async fn a_button_does_not_decide_what_is_next_when_the_first_is_answered() {
    let (api, chat) = with_chat().await;
    let (run, path) = asking_twice(&api).await;
    api.post(&format!("{path}/approve"), json!({})).await.expect(200);
    for action in ["approve", "reject"] {
        let before = chat.0.lock().unwrap().len();
        send(&api, "interactive", &click(action, &run)).await.expect(200);
        assert_eq!(said(&chat, before, 1).await, ["<@U1> You may not decide this approval"]);
    }
    second_is_open(&api, &run, &path).await;
}

/// Somebody answers the first approval between the check of a click and its
/// decision, which is made in the name of carrier.
#[tokio::test]
async fn a_button_decides_the_approval_that_was_checked() {
    for action in ["approve", "reject"] {
        let (api, chat) = with_chat().await;
        let (run, path) = asking_twice(&api).await;
        let (runs, id) = (Arc::clone(&api.app.services.runs), run.clone());
        *chat.1.lock().unwrap() = Some(Box::pin(async move {
            runs.approve(&Caller::System, &id, Decision::default()).await.unwrap();
        }));
        let before = chat.0.lock().unwrap().len();
        send(&api, "interactive", &click(action, &run)).await.expect(200);
        assert_eq!(said(&chat, before, 2).await[1], "<@U1> Step 'a' was already answered");
        second_is_open(&api, &run, &path).await;
    }
}

#[tokio::test]
async fn only_a_fresh_signature_of_slack_counts() {
    let (api, _) = with_chat().await;
    let (run, path) = asking(&api, "release").await;
    let body = click("approve", &run);
    let refused = json!({ "detail": "Invalid Slack signature" });
    let old = chrono::Utc::now().timestamp() - 3600;
    for route in ["interactive", "events"] {
        assert_eq!(send_at(&api, route, &body, old).await.expect(403), refused);
        let unsigned = deliver(&api, &format!("/api/v1/callbacks/slack/{route}"), &[], body.clone()).await;
        assert_eq!(unsigned.expect(403), refused);
    }
    send(&api, "interactive", "payload=nonsense").await.expect(400);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(api.get(&path).await.expect(200)["status"], "waiting_approval");
}

#[tokio::test]
async fn slack_checks_the_address_of_its_events() {
    let (api, _) = with_chat().await;
    let challenge = json!({ "type": "url_verification", "challenge": "abc" }).to_string();
    assert_eq!(send(&api, "events", &challenge).await.expect(200), json!({ "challenge": "abc" }));
    let reply = json!({ "type": "event_callback", "event": {
        "type": "message", "thread_ts": "1.2", "ts": "1.3", "text": "yes", "user": "U1", "channel": "C1",
    }});
    assert_eq!(send(&api, "events", &reply.to_string()).await.expect(200), json!({}));
}

#[tokio::test]
async fn a_link_decides_once_and_answers_with_a_page() {
    let (api, _) = with_chat().await;
    let (run, path) = asking(&api, "release").await;
    let page = |reply: Reply| {
        assert_eq!(reply.status.as_u16(), 200);
        assert!(reply.headers["content-type"].to_str().unwrap().starts_with("text/html"));
        String::from_utf8(reply.bytes).unwrap()
    };
    let first = page(api.get(&format!("/api/v1/callbacks/{run}/approve")).await);
    assert!(first.contains("The workflow run has been approved and will continue."), "{first}");
    assert!(!first.contains("{title}") && !first.contains("{{"), "{first}");
    api.until(&path, "/status", "completed").await;
    let second = page(api.get(&format!("/api/v1/callbacks/{run}/reject")).await);
    assert!(second.contains("This run has already been approved or rejected."), "{second}");
    api.get("/api/v1/callbacks/nope/approve").await.expect(404);
}

/// A link checker, a preview or a browser that loads ahead decides nothing.
#[tokio::test]
async fn only_opening_a_link_decides() {
    let (api, _) = with_chat().await;
    let (run, path) = asking(&api, "release").await;
    let link = format!("/api/v1/callbacks/{run}/approve");
    api.call("HEAD", &link, None).await.expect(405);
    for (name, value) in [("sec-purpose", "prefetch;prerender"), ("purpose", "prefetch"), ("x-moz", "prefetch")] {
        let request = axum::http::Request::get(&link).header(name, value).body(axum::body::Body::empty()).unwrap();
        api.send(request).await.expect(400);
    }
    assert_eq!(api.get(&path).await.expect(200)["status"], "waiting_approval");
}

#[tokio::test]
async fn a_client_may_reject_with_or_without_a_reason() {
    let (api, _) = with_chat().await;
    for (id, body) in [("a", None), ("b", Some(json!({ "reason": "too early" })))] {
        let (run, _) = asking(&api, id).await;
        let path = format!("/api/v1/callbacks/{run}/reject");
        let answer: Value = api.call("POST", &path, body.as_ref()).await.expect(200);
        assert_eq!(answer["run_id"], run.as_str());
        let stored = api.app.services.run_store.get(&run).await.unwrap().unwrap();
        assert_eq!(json!(stored.status), answer["status"]);
    }
}

#[tokio::test]
async fn a_reply_in_the_thread_answers_the_questions() {
    let (api, chat) = with_chat().await;
    let ask = json!({
        "id": "ask", "type": "ask_context", "questions": ["Which repo?", "Which branch?"], "slack_channel": "C7",
    });
    save(&api, json!({ "id": "context", "name": "Context", "steps": [ask] })).await;
    let start = json!({ "workflow_id": "context", "user_request": "x" });
    let started = api.post("/api/v1/workflows/runs", start).await.expect(200);
    let path = format!("/api/v1/workflows/runs/{}", started["id"].as_str().unwrap());
    api.until(&path, "/status", "waiting_approval").await;
    assert_eq!(chat.0.lock().unwrap()[0].0, "C7");

    // The mock gives every message this timestamp.
    let reply = json!({ "type": "event_callback", "event": {
        "type": "message", "channel": "C7", "user": "U1", "ts": "1700000000.000200",
        "thread_ts": "1700000000.000100", "text": "1. acme/api\n2. main",
    }});
    assert_eq!(send(&api, "events", &reply.to_string()).await.expect(200), json!({}));
    let done = api.until(&path, "/status", "completed").await;
    let answers = done["intermediate_outputs"]["ask_answers"].to_string();
    assert!(answers.contains("acme/api") && answers.contains("main"), "{done}");
    // Slack sends an event again when it is unsure; nothing waits any more.
    assert_eq!(send(&api, "events", &reply.to_string()).await.expect(200), json!({}));
}

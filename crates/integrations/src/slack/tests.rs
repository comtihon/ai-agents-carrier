use std::collections::HashMap;
use std::sync::Arc;

use carrier_core::ports::Messaging;
use carrier_core::{json, Error, Value};

use super::*;
use crate::shared::signature::sign;
use crate::testing::{clients, Api, Secrets};

const TOKEN: &str = "xoxb-test-token-000111222";

fn slack(api: &Api) -> Slack {
    let secrets = Secrets(HashMap::from([("SLACK_BOT_TOKEN".to_owned(), TOKEN.to_owned())]));
    Slack::new(clients().trusted, Arc::new(secrets)).at(api.url())
}

async fn form(api: &Api, index: usize) -> Vec<(String, String)> {
    let mut fields: Vec<_> = url::form_urlencoded::parse(&api.requests().await[index].body).into_owned().collect();
    fields.sort();
    fields
}

fn pairs(fields: &[(&str, &str)]) -> Vec<(String, String)> {
    fields.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
}

#[tokio::test]
async fn posting() {
    let api = Api::start().await;
    api.on("POST /chat.postMessage", 200, json!({"ok": true, "ts": "1.1", "channel": "C1"}));
    let slack = slack(&api);
    assert_eq!(slack.post("C1", None, json!({"text": "hello"})).await.unwrap(), "1.1");
    slack.post("C1", Some("1.1"), json!({"text": "x", "unfurl_links": true, "blocks": [1]})).await.unwrap();
    slack.post("C1", None, json!({"text": format!("leak {TOKEN}")})).await.unwrap();
    let bodies = api.bodies("POST /chat.postMessage").await;
    assert_eq!(bodies[0], json!({"channel": "C1", "text": "hello", "unfurl_links": false, "unfurl_media": false}));
    assert_eq!(
        bodies[1],
        json!({
        "channel": "C1", "text": "x", "unfurl_links": true, "unfurl_media": false, "thread_ts": "1.1", "blocks": [1]})
    );
    assert!(!bodies[2].to_string().contains(TOKEN));
    assert_eq!(api.requests().await[0].headers["authorization"], format!("Bearer {TOKEN}"));
}

#[tokio::test]
async fn reading() {
    let api = Api::start().await;
    api.on(
        "POST /conversations.history",
        200,
        json!({"ok": true, "messages": [
        {"ts": "9.1", "user": "U9", "text": "FRIST 128498: 3"}, {"ts": "9.0", "bot_id": "B1", "thread_ts": "8.0"}]}),
    );
    api.on("POST /conversations.replies", 200, json!({"ok": true, "messages": []}));
    let slack = slack(&api);
    assert_eq!(
        slack.history("C1", None, Some("100"), 200).await.unwrap(),
        [
            json!({"id": "9.1", "channel": "C1", "text": "FRIST 128498: 3", "author": "U9", "thread_id": null,
               "ts": "9.1", "user": "U9", "thread_ts": null}),
            json!({"id": "9.0", "channel": "C1", "text": "", "author": "B1", "thread_id": "8.0",
               "ts": "9.0", "user": "B1", "thread_ts": "8.0"}),
        ]
    );
    slack.history("C1", Some("1.1"), None, 0).await.unwrap();
    assert_eq!(form(&api, 0).await, pairs(&[("channel", "C1"), ("limit", "200"), ("oldest", "100")]));
    assert_eq!(form(&api, 1).await, pairs(&[("channel", "C1"), ("ts", "1.1")]));
}

#[tokio::test]
async fn direct_messages_updates_and_deletes() {
    let api = Api::start().await;
    api.on("POST /conversations.open", 200, json!({"ok": true, "channel": {"id": "D123"}}));
    api.on("POST /chat.delete", 200, json!({"ok": true}));
    api.on("POST /chat.update", 200, json!({"ok": true}));
    let slack = slack(&api);
    assert_eq!(slack.open_dm("U1").await.unwrap(), "D123");
    slack.delete("C1", "1.1").await.unwrap();
    slack.update("C1", "1.1", json!({"text": "new"})).await.unwrap();
    assert_eq!(form(&api, 0).await, pairs(&[("users", "U1")]));
    assert_eq!(form(&api, 1).await, pairs(&[("channel", "C1"), ("ts", "1.1")]));
    assert_eq!(api.bodies("POST /chat.update").await, [json!({"channel": "C1", "ts": "1.1", "text": "new"})]);
}

#[tokio::test]
async fn errors_name_slacks_code_and_never_the_token() {
    let api = Api::start().await;
    api.on("POST /conversations.open", 200, json!({"ok": false, "error": "missing_scope"}));
    api.on("POST /chat.postMessage", 429, json!({"ok": false, "error": "ratelimited"}));
    let slack = slack(&api);
    assert_eq!(
        slack.open_dm("U1").await.unwrap_err(),
        Error::Upstream("Slack conversations.open returned error 'missing_scope'".into())
    );
    assert!(slack.post("C1", None, json!({})).await.unwrap_err().is_transient());
    let sent = api.requests().await.len();
    for result in [
        slack.open_dm("").await.map(drop),
        slack.delete("C1", "").await,
        slack.history("C1", Some(""), None, 1).await.map(drop),
        slack.post("C1", None, Value::Null).await.map(drop),
        Slack::new(clients().trusted, Arc::new(Secrets(HashMap::new()))).post("C", None, json!({})).await.map(drop),
    ] {
        assert!(result.is_err());
    }
    assert_eq!(api.requests().await.len(), sent);
}

#[test]
fn request_signatures() {
    let inbound = SlackInbound::new("secret", true);
    let good = format!("v0={}", sign("secret", b"v0:1000:body"));
    for (timestamp, signature, now, valid) in [
        ("1000", good.as_str(), 1100, true),
        ("1000", good.as_str(), 1301, false),
        ("1001", good.as_str(), 1100, false),
        ("1000", &good[3..], 1100, false),
        ("x", good.as_str(), 1100, false),
    ] {
        let result = inbound.verify(b"body", Some(timestamp), Some(signature), now);
        assert_eq!(result.is_ok(), valid, "{timestamp} {signature} {now}");
    }
    assert_eq!(inbound.verify(b"body", None, None, 0), Err(Error::Forbidden("Invalid Slack signature".into())));
}

fn interactive(payload: &Value) -> Vec<u8> {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("payload", &payload.to_string())
        .finish()
        .into_bytes()
}

#[test]
fn clicks() {
    let inbound = SlackInbound::new("s", true);
    let click = |action: &str| {
        inbound.click(&interactive(&json!({
            "actions": [{"action_id": action, "value": "run-1#r1"}], "user": {"id": "U1", "name": "kim"},
            "channel": {"id": "C1"}, "container": {"message_ts": "1.1"}})))
    };
    let approved = click("approve").unwrap().unwrap();
    assert_eq!(
        approved,
        Click {
            action: ClickAction::Approve,
            target: "run-1".into(),
            request: Some("r1".into()),
            user_name: "kim".into(),
            user_id: "U1".into(),
            channel: "C1".into(),
            message_ts: "1.1".into(),
        }
    );
    assert_eq!(
        approved.response(),
        json!({
        "replace_original": true, "text": "✅ Approved by kim",
        "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "✅ Approved by kim"}}]})
    );
    for (action, notice) in [
        ("reject", "🚫 Rejected by kim"),
        ("ds_approval_approve", "✅ Deletion approved by kim"),
        ("ds_approval_reject", "🚫 Deletion rejected by kim"),
        ("ds_approval_veto", "🛑 Cancelled by kim"),
    ] {
        assert_eq!(click(action).unwrap().unwrap().notice(), notice);
    }
    assert_eq!(click("other").unwrap(), None);
    assert_eq!(inbound.click(&interactive(&json!({"actions": []}))).unwrap(), None);
    for body in [interactive(&json!({"actions": [{"action_id": "approve"}]})), b"payload=x".to_vec(), Vec::new()] {
        assert!(matches!(inbound.click(&body), Err(Error::BadRequest(_))));
    }
}

#[test]
fn events() {
    let inbound = SlackInbound::new("s", true);
    let message = |fields: Value| {
        let mut event = json!({"type": "message", "ts": "2.0", "thread_ts": "1.0", "text": " 1. yes "});
        event.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        json!({"type": "event_callback", "event": event})
    };
    let reply = SlackEvent::Reply { thread_ts: "1.0".into(), text: "1. yes".into() };
    for (body, expected) in [
        (json!({"type": "url_verification", "challenge": "c"}), SlackEvent::Challenge("c".into())),
        (message(json!({})), reply),
        (message(json!({"bot_id": "B"})), SlackEvent::Ignored),
        (message(json!({"subtype": "message_changed"})), SlackEvent::Ignored),
        (message(json!({"thread_ts": null})), SlackEvent::Ignored),
        (message(json!({"thread_ts": "2.0"})), SlackEvent::Ignored),
        (message(json!({"type": "reaction_added"})), SlackEvent::Ignored),
        (json!({"type": "app_rate_limited"}), SlackEvent::Ignored),
    ] {
        assert_eq!(inbound.event(body.to_string().as_bytes()).unwrap(), expected, "{body}");
    }
    assert!(inbound.event(b"{").is_err());
}

#[test]
fn answers() {
    for (reply, questions, expected) in [
        ("yes\n\n no ", 2, &["yes", "no"][..]),
        ("2) b\n1. a\n9. z", 2, &["a", "b"]),
        ("2. b\nnoise", 2, &["", "b"]),
        ("only", 3, &["only", "", ""]),
        ("a\nb", 0, &["a"]),
        ("0. x", 1, &["0. x"]),
        ("", 1, &[""]),
    ] {
        let answers = parse_answers(reply, questions);
        assert_eq!(answers.values().map(String::as_str).collect::<Vec<_>>(), expected, "{reply}");
        assert!(answers.contains_key("0"));
    }
}

/// Nothing can be checked then, so as little as possible is believed.
#[test]
fn without_a_signing_secret() {
    let click = |action: &str| {
        let payload = json!({"actions": [{"action_id": action, "value": "x"}]}).to_string();
        url::form_urlencoded::Serializer::new(String::new()).append_pair("payload", &payload).finish()
    };
    let event = br#"{"type": "url_verification", "challenge": "c"}"#;
    for (secret, has_bot, run, case) in [("", false, true, false), ("", true, true, true), ("s", false, true, true)] {
        let inbound = SlackInbound::new(secret, has_bot);
        assert_eq!(inbound.verify(b"x", None, None, 0).is_ok(), secret.is_empty());
        for (action, allowed) in
            [("approve", run), ("reject", run), ("ds_approval_approve", case), ("ds_approval_veto", case)]
        {
            assert_eq!(inbound.click(click(action).as_bytes()).is_ok(), allowed, "{action} {secret:?} {has_bot}");
        }
        assert_eq!(inbound.event(event).is_ok(), case, "{secret:?} {has_bot}");
    }
}

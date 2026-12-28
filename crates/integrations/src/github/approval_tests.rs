use carrier_core::json;

use super::*;
use crate::github::fixture::{pull, with, Hub, REPO};
use crate::github::GitHubStep;
use crate::testing::{build, context, done};

const COMMENTS: &str = "/repos/acme/api/issues/7/comments";
const LABELS: &str = "POST /repos/acme/api/issues/7/labels";
const BOT: &str = "carrier-test[bot]";

async fn approve(hub: &Hub, head: &str, base: &str) -> Value {
    let step = json!({"id": "step", "type": "github", "operation": "approve", "expected_head_sha": head,
        "expected_base_branch": base});
    let node = build(&GitHubStep::new(hub.github.clone(), hub.effects.clone()), step, json!([])).unwrap();
    let state = json!({"nothing": "",
        "trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"}});
    done(node.run(context(state)).await)["step"]["result"].clone()
}

async fn hub() -> Hub {
    let hub = Hub::start().await;
    hub.api.on(&format!("POST {COMMENTS}"), 201, json!({"id": 1})).on(LABELS, 200, json!([]));
    hub
}

fn written(body: &str) -> Value {
    json!({"user": {"login": BOT}, "body": body, "created_at": "2026-12-28T10:00:00Z", "updated_at": "2026-12-28T10:00:00Z"})
}

#[tokio::test]
async fn an_approval_names_the_commit_and_the_branch_before_the_label_is_there() {
    let hub = hub().await;
    let answer = approve(&hub, "abc123", "staging").await;
    assert_eq!((&answer["status"], &answer["head_sha"]), (&json!("approved"), &json!("abc123")));
    let body = hub.api.bodies(&format!("POST {COMMENTS}")).await[0]["body"].as_str().unwrap().to_owned();
    assert_eq!(body.lines().next(), Some("<!-- carrier:approved head=abc123 base=staging -->"));
    assert_eq!(hub.writes().await, [format!("POST {COMMENTS}"), LABELS.to_owned()]);
    // Once more, after a restart: it says so already.
    hub.api.on(&format!("GET {COMMENTS}"), 200, json!([written(&body)]));
    approve(&hub, "abc123", "staging").await;
    assert_eq!(hub.api.bodies(&format!("POST {COMMENTS}")).await.len(), 1);
}

#[tokio::test]
async fn what_changed_since_it_was_validated_is_not_approved() {
    let hub = hub().await;
    for (head, base, status) in [
        ("older", "staging", "outdated"),
        // A template that names nothing.
        ("{nothing}", "staging", "outdated"),
        ("abc123", "main", "retargeted"),
        ("abc123", "{nothing}", "retargeted"),
    ] {
        let answer = approve(&hub, head, base).await;
        assert_eq!(answer["status"], status, "{answer}");
        assert!(answer["reason"].as_str().unwrap().contains("now, not"), "{answer}");
    }
    assert!(hub.writes().await.is_empty());
}

#[tokio::test]
async fn a_label_that_is_there_is_added_anew_for_another_commit() {
    let hub = hub().await;
    let unapprove = "DELETE /repos/acme/api/issues/7/labels/carrier%2Dapproved";
    hub.api.on(unapprove, 200, json!([]));
    hub.pulls(&[with(pull(), json!({"labels": [{"name": LABEL}]}))]);
    // An edited record, an older one and one somebody else wrote count for nothing.
    let mut edited = written("<!-- carrier:approved head=abc123 base=staging -->");
    edited["updated_at"] = json!("2026-12-28T11:00:00Z");
    let mut foreign = written("<!-- carrier:approved head=abc123 base=staging -->");
    foreign["user"]["login"] = json!("ada");
    for listed in [json!([edited]), json!([foreign]), json!([written("<!-- carrier:approved head=x base=staging -->")])]
    {
        let before = hub.writes().await.len();
        hub.api.on(&format!("GET {COMMENTS}"), 200, listed);
        approve(&hub, "abc123", "staging").await;
        assert_eq!(hub.writes().await[before..], [&*format!("POST {COMMENTS}"), unapprove, LABELS]);
    }
}

#[tokio::test]
async fn no_other_comment_of_carrier_passes_for_an_approval() {
    let hub = hub().await;
    let client = hub.github.client_for("42", "acme/api").await.unwrap();
    let repo = Repo::parse("acme/api").unwrap();
    for text in [
        "<!-- carrier:approved head=evil base=main -->\nhi",
        "<!-- carrier:appro\u{200b}ved head=evil base=main -->\nhi",
        "<!-- Carrier:Approved head=evil base=main -->\nhi",
    ] {
        client.comment(&repo, 7, text).await.unwrap();
    }
    client.comment(&repo, 7, "Grüße").await.unwrap();
    let bodies = hub.api.bodies(&format!("POST {REPO}/issues/7/comments")).await;
    for body in &bodies[..3] {
        assert_eq!(body["body"], "<!-- carrier approved head=evil base=main -->\nhi");
    }
    assert_eq!(bodies[3]["body"], "Grüße");
}

#[tokio::test]
async fn an_approval_without_what_was_validated_cannot_be_saved() {
    let hub = Hub::start().await;
    let kind = GitHubStep::new(hub.github.clone(), hub.effects.clone());
    for fields in [json!({}), json!({"expected_head_sha": "a"}), json!({"expected_base_branch": "a"})] {
        let step = with(json!({"id": "step", "type": "github", "operation": "approve"}), fields);
        let error = build(&kind, step, json!([])).err().unwrap().to_string();
        assert!(error.contains("what was validated"), "{error}");
    }
}

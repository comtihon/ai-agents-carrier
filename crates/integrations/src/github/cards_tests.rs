use carrier_core::model::RunStatus;
use carrier_core::ports::MaintenanceJob;
use carrier_core::{json, Object, Value};

use crate::github::fixture::{pull, with, Hub};
use crate::testing::object;

/// The run for `abc123` of pull request 7 shows `card`.
async fn asking(card: Value) -> Hub {
    let hub = Hub::start().await;
    let rule = json!({"name": "fix", "events": ["pull_request"], "actions": ["opened"], "action": "workflow",
                      "workflow_id": "fix", "dedupe": "pr_head"});
    hub.policy(json!({"rules": [rule], "auto_merge": {"base_branches": ["staging"]}})).await;
    hub.pulls(&[pull()]);
    deliver(&hub, "opened", pull()).await;
    hub.starter.runs.0.lock().unwrap()[0].status = RunStatus::WaitingApproval;
    hub.starter.cards.lock().unwrap().insert("run-1".into(), object(card));
    hub
}

async fn deliver(hub: &Hub, action: &str, pr: Value) {
    hub.pulls(std::slice::from_ref(&pr));
    let event = json!({"action": action, "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
                       "sender": {"login": "ada", "type": "User"}, "pull_request": pr});
    hub.deliver("pull_request", &format!("{action}-{}", pr["head"]["sha"]), &event).await;
}

fn status(hub: &Hub) -> RunStatus {
    hub.starter.runs.0.lock().unwrap()[0].status
}

fn at(sha: &str) -> Value {
    let mut pr = pull();
    pr["head"]["sha"] = json!(sha);
    pr
}

fn stuck() -> Value {
    json!({"type": "stuck", "head_sha": "abc123"})
}

#[tokio::test]
async fn a_request_ends_with_what_it_is_about() {
    let closed = || with(pull(), json!({"state": "closed"}));
    let tokens = json!({"type": "dynamic_approval", "decisions": [{"kind": "stuck"}]});
    let plan = json!({"type": "dynamic_approval", "decisions": [{"kind": "plan"}]});
    let (open, gone) = (RunStatus::WaitingApproval, RunStatus::Cancelled);
    for (card, action, pr, expected) in [
        (stuck(), "synchronize", at("newer"), gone),
        // The event of a commit the request knows already.
        (stuck(), "synchronize", pull(), open),
        (stuck(), "edited", at("newer"), open),
        (stuck(), "closed", closed(), gone),
        (tokens.clone(), "synchronize", at("newer"), open),
        (tokens, "closed", closed(), gone),
        // Not a question of how to go on.
        (plan, "closed", closed(), open),
        (json!({"plan": "Deploy?"}), "closed", closed(), open),
    ] {
        let hub = asking(card.clone()).await;
        deliver(&hub, action, pr).await;
        assert_eq!(status(&hub), expected, "{action} {card}");
    }
}

#[tokio::test]
async fn an_event_that_got_lost_is_made_up_for() {
    let hub = asking(stuck()).await;
    let withdrawn = async || hub.reconciler().run(Object::new()).await.unwrap()["requests_withdrawn"].clone();
    assert_eq!((withdrawn().await, status(&hub)), (json!(0), RunStatus::WaitingApproval));
    hub.pulls(&[at("newer")]);
    assert_eq!((withdrawn().await, status(&hub)), (json!(1), RunStatus::Cancelled));
}

/// The rule leaves pull requests with the label alone, and the workflow set it
/// when it asked.
#[tokio::test]
async fn a_new_commit_is_worked_on_although_a_person_was_asked() {
    let labelled = |sha: &str| with(at(sha), json!({"labels": [{"name": "carrier-needs-human"}]}));
    for (label, runs) in [(json!("carrier-needs-human"), 2), (Value::Null, 1)] {
        let mut card = stuck();
        card["label"] = label.clone();
        let hub = asking(card).await;
        let rule = json!({"name": "fix", "events": ["pull_request"], "actions": ["opened", "synchronize"],
                          "action": "workflow", "workflow_id": "fix", "dedupe": "pr_head",
                          "exclude_labels": ["carrier-needs-human"]});
        hub.policy(json!({"rules": [rule], "auto_merge": {"base_branches": ["staging"]}})).await;
        let removal = "DELETE /repos/acme/api/issues/7/labels/carrier%2Dneeds%2Dhuman";
        hub.api.on(removal, 200, json!([]));
        deliver(&hub, "synchronize", labelled("newer")).await;
        assert_eq!(status(&hub), RunStatus::Cancelled);
        assert_eq!(hub.api.calls(removal).await.len(), runs - 1);
        assert_eq!(hub.starter.runs.0.lock().unwrap().len(), runs, "{label}");
    }
}

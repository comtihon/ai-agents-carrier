use super::*;
use crate::github::fixture::{pull, with, Hub, REPO};

const CLAIM: &str = "carrier-fixing";

fn claimed(changes: Value) -> Value {
    let claim = json!({"labels": [{"name": "Carrier-Fixing"}], "updated_at": "2020-01-01T00:00:00Z"});
    with(with(pull(), claim), changes)
}

/// The rule excludes what is claimed, as it should.
async fn hub(rule: Value) -> Hub {
    let hub = Hub::start().await;
    let base = json!({"name": "fix", "events": ["check_run"], "pull_request": true, "action": "workflow",
                      "workflow_id": "fix", "dedupe": "pr_head", "wait_for_all_checks": true,
                      "exclude_labels": [CLAIM, "carrier-needs-human"]});
    hub.policy(json!({"rules": [with(base, rule)]})).await;
    hub.pulls(&[claimed(json!({}))]);
    hub.api.on(&format!("DELETE {REPO}/issues/7/labels/carrier%2Dfixing"), 200, json!([]));
    hub
}

async fn pass(hub: &Hub, params: Value) -> Value {
    let job = ReleaseClaimsJob::new(hub.router.clone());
    job.run(params.as_object().cloned().unwrap()).await.unwrap()["released"].clone()
}

/// A run of `workflow` for pull request 7.
fn started(hub: &Hub, workflow: &str, status: RunStatus) {
    let mut run = Run::new("r", workflow, "");
    run.status = status;
    let payload = json!({"repo": "Acme/api", "pr_number": 7, "installation_id": "42"});
    run.state.insert("trigger_payload".into(), payload);
    *hub.starter.runs.0.lock().unwrap() = vec![run];
}

#[tokio::test]
async fn a_claim_nobody_holds_is_removed_a_few_times_per_head() {
    let hub = hub(json!({})).await;
    started(&hub, "fix", RunStatus::Cancelled);
    for expected in [1, 1, 0] {
        assert_eq!(pass(&hub, json!({})).await, expected);
    }
    hub.pulls(&[claimed(json!({"head": {"ref": "b", "sha": "next"}}))]);
    assert_eq!(pass(&hub, json!({})).await, 1, "another head counts anew");
}

#[tokio::test]
async fn a_claim_of_an_unfinished_run_stays() {
    let hub = hub(json!({})).await;
    // Of any workflow: a person may have started it by hand.
    for (workflow, status) in [("fix", RunStatus::Running), ("other", RunStatus::WaitingApproval)] {
        started(&hub, workflow, status);
        assert_eq!(pass(&hub, json!({})).await, 0, "{workflow}");
    }
    assert!(hub.api.calls("DELETE").await.is_empty());
}

#[tokio::test]
async fn only_pull_requests_a_rule_is_about() {
    let cases = [
        (json!({"repos": ["acme/web"]}), json!({})),
        (json!({"enabled": false}), json!({})),
        (json!({"authors": ["renovate[bot]"]}), json!({})),
        (json!({}), json!({"labels": [{"name": CLAIM}, {"name": "carrier-needs-human"}]})),
        (json!({"exclude_labels": []}), json!({"labels": [{"name": CLAIM}, {"name": "carrier-approved"}]})),
        (json!({}), json!({"labels": [{"name": "dependencies"}]})),
        (json!({}), json!({"updated_at": "2099-01-01T00:00:00Z"})),
        (json!({}), json!({"updated_at": null})),
    ];
    for (rule, changes) in cases {
        let hub = hub(rule.clone()).await;
        hub.pulls(&[claimed(changes.clone())]);
        assert_eq!(pass(&hub, json!({})).await, 0, "{rule} {changes}");
        assert!(hub.api.calls("DELETE").await.is_empty(), "{rule} {changes}");
    }
}

#[tokio::test]
async fn a_failed_removal_is_tried_again() {
    let hub = hub(json!({})).await;
    let delete = format!("DELETE {REPO}/issues/7/labels/carrier%2Dfixing");
    hub.api.on(&delete, 502, json!({}));
    for _ in 0..3 {
        assert_eq!(pass(&hub, json!({"max_attempts": 1})).await, 0);
    }
    hub.api.on(&delete, 200, json!([]));
    assert_eq!(pass(&hub, json!({"max_attempts": 1})).await, 1);
}

#[tokio::test]
async fn removals_are_counted_anew_after_a_person_gave_the_pull_request_back() {
    let hub = hub(json!({})).await;
    started(&hub, "fix", RunStatus::Cancelled);
    for expected in [1, 1, 0] {
        assert_eq!(pass(&hub, json!({})).await, expected);
    }
    hub.github.claims.note("again:fix:acme/api:7:abc123", "20261229T100100Z", REMEMBER).await.unwrap();
    assert_eq!(pass(&hub, json!({})).await, 1);
}

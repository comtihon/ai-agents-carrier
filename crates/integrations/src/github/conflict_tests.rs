use carrier_core::ports::MaintenanceJob;
use carrier_core::Error;

use super::*;
use crate::github::fixture::{check, pull, with, Hub, REPO};

const APPROVED: &str = "carrier-approved";

fn rule() -> Value {
    json!({"name": "fix", "events": ["check_run"], "pull_request": true, "authors": ["dependabot[bot]"],
           "exclude_labels": ["carrier-fixing", "carrier-needs-human", APPROVED], "wait_for_all_checks": true,
           "dedupe": "pr_head", "action": "workflow", "workflow_id": "fix",
           "restart_on_conflict": true, "restart_ignores_labels": [APPROVED]})
}

/// Pull request 7 at `sha` with these labels.
fn at(hub: &Hub, sha: &str, mergeable: Value, labels: &[&str]) {
    let labels: Vec<Value> = labels.iter().map(|name| json!({"name": name})).collect();
    let mut pr = with(pull(), json!({"mergeable": mergeable, "labels": labels}));
    pr["head"]["sha"] = json!(sha);
    hub.pulls(&[pr]);
}

fn base(hub: &Hub, tip: &str) {
    hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": tip}}));
}

fn ended(hub: &Hub, status: RunStatus) {
    hub.starter.runs.0.lock().unwrap().last_mut().unwrap().status = status;
}

/// A run that a check started for pull request 7 is completed, its pull request
/// approved, and then `staging` moved to `tip`: a conflict.
async fn approved(changes: Value) -> Hub {
    let hub = Hub::start().await;
    hub.policy(json!({"rules": [with(rule(), changes)]})).await;
    hub.checks("abc123", json!([check("test", "success")]));
    let event = json!({
        "action": "completed", "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
        "check_run": {"name": "test", "head_sha": "abc123", "status": "completed", "conclusion": "success",
                      "pull_requests": [{"number": 7, "base": {"ref": "staging"}, "head": {"ref": "b"}}]},
    });
    hub.deliver("check_run", "first", &event).await;
    assert_eq!(hub.started().len(), 1);
    ended(&hub, RunStatus::Completed);
    base(&hub, "tip");
    at(&hub, "abc123", json!(false), &["dependencies", APPROVED]);
    hub
}

async fn pass_with(hub: &Hub, params: Value) -> Value {
    let params = with(json!({"min_age_minutes": 0}), params);
    hub.reconciler().run(params.as_object().cloned().unwrap()).await.unwrap()
}

/// Runs a pass started for conflicts.
async fn pass(hub: &Hub) -> Value {
    let done = pass_with(hub, json!({})).await;
    assert_eq!(done["errors"], 0);
    done["conflicts_started"].clone()
}

fn keys(hub: &Hub) -> Vec<String> {
    hub.starter.requests().into_iter().skip(1).filter_map(|r| r.pr_head_dedup_key).collect()
}

#[tokio::test]
async fn an_approved_pull_request_that_got_a_conflict_gets_another_run() {
    let hub = approved(json!({})).await;
    // Nobody else picks it up.
    assert_eq!(hub.sweeper().run(Default::default()).await.unwrap()["started"], 0);
    assert_eq!(pass(&hub).await, 1);
    let run = hub.starter.requests().remove(1);
    assert_eq!(run.workflow_id, "fix");
    assert_eq!(run.pr_head_dedup_key.as_deref(), Some("acme/api:7:abc123:conflict-tip"));
    assert_eq!(run.state["trigger_info"]["retry_of"], "run-1");
    assert_eq!(run.state["trigger_info"]["conflict_with"], "tip");
    let payload = &run.state["trigger_payload"];
    assert_eq!((&payload["pr_number"], &payload["installation_id"]), (&json!(7), &json!("42")));
    assert_eq!(payload["labels"], json!(["dependencies", APPROVED]), "as they are now");
}

#[tokio::test]
async fn only_what_github_calls_a_conflict() {
    let hub = approved(json!({})).await;
    for mergeable in [Value::Null, json!(true)] {
        at(&hub, "abc123", mergeable, &[APPROVED]);
        assert_eq!(pass(&hub).await, 0);
    }
    at(&hub, "abc123", json!(false), &[APPROVED]);
    assert_eq!(pass(&hub).await, 1, "looked at again");
}

#[tokio::test]
async fn off_unless_the_rule_says_so_and_never_against_its_filters() {
    let off = json!({"restart_on_conflict": false, "restart_ignores_labels": []});
    for (changes, labels) in [
        (off, vec![]),
        (json!({"enabled": false}), vec![]),
        (json!({"restart_ignores_labels": []}), vec![APPROVED]),
        (json!({"authors": ["renovate[bot]"]}), vec![APPROVED]),
        (json!({"repos": ["acme/web"]}), vec![APPROVED]),
        (json!({"name": "another rule with this workflow"}), vec![APPROVED]),
        (json!({}), vec![APPROVED, "carrier-needs-human"]),
        (json!({}), vec!["Carrier-Fixing"]),
    ] {
        let hub = approved(json!({})).await;
        at(&hub, "abc123", json!(false), &labels);
        hub.policy(json!({"rules": [with(rule(), changes.clone())]})).await;
        assert_eq!(pass(&hub).await, 0, "{changes} {labels:?}");
    }
}

#[tokio::test]
async fn a_label_added_after_the_list_was_read_counts() {
    let hub = approved(json!({})).await;
    let labels = json!([{"name": "carrier-needs-human"}]);
    let now = with(pull(), json!({"mergeable": false, "labels": labels}));
    hub.api.on(&format!("GET {REPO}/pulls/7"), 200, now);
    assert_eq!(pass_with(&hub, json!({})).await["conflicts_checked"], 1);
    assert_eq!(hub.started().len(), 1);
}

#[tokio::test]
async fn once_per_state_of_the_base_branch_and_a_few_times_per_head() {
    let hub = approved(json!({})).await;
    assert_eq!(pass(&hub).await, 1);
    assert_eq!(pass(&hub).await, 0, "it runs");
    ended(&hub, RunStatus::Completed);
    assert_eq!(pass(&hub).await, 0, "this conflict had its run");
    base(&hub, "tip2");
    assert_eq!(pass(&hub).await, 1);
    ended(&hub, RunStatus::Completed);
    base(&hub, "tip3");
    assert_eq!(pass(&hub).await, 0, "two per head");
    // What was started counts, also when nobody has the runs any more.
    hub.starter.runs.0.lock().unwrap().truncate(1);
    assert_eq!(pass(&hub).await, 0);
    // The run pushed a commit, which conflicts in turn. No run has its key.
    at(&hub, "merged", json!(false), &[APPROVED]);
    assert_eq!(pass(&hub).await, 1);
    let expected = ["abc123:conflict-tip", "abc123:conflict-tip2", "merged:conflict-tip3"];
    assert_eq!(keys(&hub), expected.map(|key| format!("acme/api:7:{key}")));
    assert_eq!(hub.starter.requests()[3].state["trigger_payload"]["sha"], "merged");
}

#[tokio::test]
async fn not_while_a_run_works_on_the_pull_request_or_right_after() {
    let hub = approved(json!({})).await;
    ended(&hub, RunStatus::WaitingApproval);
    assert_eq!(pass(&hub).await, 0);
    ended(&hub, RunStatus::Rejected);
    assert_eq!(pass(&hub).await, 0, "a person said no");
    ended(&hub, RunStatus::Completed);
    assert_eq!(pass_with(&hub, json!({"min_age_minutes": 10})).await["conflicts_checked"], 0);
    assert_eq!(pass(&hub).await, 1);
}

#[tokio::test]
async fn a_restart_that_fails_or_is_cancelled_is_repeated_as_any_run() {
    let hub = approved(json!({})).await;
    pass(&hub).await;
    // It ended before the workflow removed the label.
    ended(&hub, RunStatus::Failed);
    let done = pass_with(&hub, json!({})).await;
    assert_eq!((&done["started"], &done["conflicts_started"]), (&json!(1), &json!(0)));
    ended(&hub, RunStatus::Failed);
    assert_eq!(pass_with(&hub, json!({})).await["started"], 1);
    ended(&hub, RunStatus::Failed);
    let done = pass_with(&hub, json!({})).await;
    assert_eq!((&done["started"], &done["conflicts_started"]), (&json!(0), &json!(0)));
    let expected = ["", ":retry1", ":retry2"].map(|retry| format!("acme/api:7:abc123:conflict-tip{retry}"));
    assert_eq!(keys(&hub), expected);

    let hub = approved(json!({})).await;
    for expected in [1, 1, 0] {
        assert_eq!(pass(&hub).await, expected);
        ended(&hub, RunStatus::Cancelled);
    }
}

#[tokio::test]
async fn a_start_that_was_refused_does_not_count() {
    let hub = approved(json!({})).await;
    *hub.starter.refuse.lock().unwrap() = Some(Error::Conflict("another replica was first".into()));
    for _ in 0..3 {
        assert_eq!(pass(&hub).await, 0);
    }
    *hub.starter.refuse.lock().unwrap() = None;
    assert_eq!(pass(&hub).await, 1);
}

#[tokio::test]
async fn github_that_does_not_answer_starts_nothing() {
    let hub = approved(json!({})).await;
    hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 502, json!({}));
    assert_eq!(pass_with(&hub, json!({})).await["errors"], 1);
    assert_eq!(hub.started().len(), 1);
    base(&hub, "tip");
    assert_eq!(pass(&hub).await, 1);
}

#[tokio::test]
async fn a_pass_asks_little_and_the_next_one_goes_on() {
    let hub = approved(json!({})).await;
    let one =
        |number: u64| with(pull(), json!({"number": number, "labels": [{"name": APPROVED}], "mergeable": number != 9}));
    // Number 6 never had a run and takes nobody's turn.
    hub.pulls(&[one(6), one(7), one(8), one(9)]);
    let first = hub.starter.runs.0.lock().unwrap()[0].clone();
    for number in [8, 9, 10] {
        let mut run = Run { id: format!("r{number}"), ..first.clone() };
        run.pr_head_dedup_key = Some(format!("acme/api:{number}:abc123"));
        run.state["trigger_payload"]["pr_number"] = json!(number);
        hub.starter.runs.0.lock().unwrap().push(run);
    }
    let mut started = Vec::new();
    for _ in 0..3 {
        let done = pass_with(&hub, json!({"max_conflict_checks": 1})).await;
        assert_eq!(done["conflicts_checked"], 1);
        started.push(done["conflicts_started"].clone());
    }
    assert_eq!(started, [0, 0, 1]);
    // Pull request 10 is closed: not listed, not asked about.
    assert_eq!(hub.api.calls(&format!("GET {REPO}/pulls/")).await.iter().filter(|c| c.ends_with("/10")).count(), 0);
}

#[tokio::test]
async fn however_many_runs_there_were_since() {
    let hub = approved(json!({})).await;
    let first = hub.starter.runs.0.lock().unwrap()[0].clone();
    for number in 100..250 {
        let mut run = Run { id: format!("r{number}"), created_at: Utc::now(), ..first.clone() };
        run.pr_head_dedup_key = Some(format!("acme/web:{number}:abc123"));
        hub.starter.runs.0.lock().unwrap().push(run);
    }
    assert_eq!(pass(&hub).await, 1);
    assert_eq!(hub.starter.requests()[1].state["trigger_info"]["retry_of"], first.id);
}

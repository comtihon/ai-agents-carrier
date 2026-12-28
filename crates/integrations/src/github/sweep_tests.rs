use super::*;
use crate::github::fixture::{check, pull, running, with, Hub, REPO};

fn rule(changes: Value) -> Value {
    let base = json!({"name": "wait", "events": ["check_run"], "pull_request": true, "action": "workflow",
                      "workflow_id": "fix", "dedupe": "pr_head", "wait_for_all_checks": true});
    with(base, changes)
}

async fn hub(rules: Value) -> Hub {
    let hub = Hub::start().await;
    hub.policy(json!({"rules": rules})).await;
    hub
}

async fn sweep(hub: &Hub, budget: u64) -> Value {
    hub.sweeper().run([("max_gate_evaluations".to_owned(), json!(budget))].into_iter().collect()).await.unwrap()
}

fn numbered(number: u64, sha: &str) -> Value {
    with(pull(), json!({"number": number, "head": {"ref": "b", "sha": sha}}))
}

#[tokio::test]
async fn starts_what_a_lost_delivery_left_behind_once() {
    let hub = hub(json!([rule(json!({}))])).await;
    assert_eq!(sweep(&hub, 50).await["started"], 1);
    let run = hub.starter.requests().remove(0);
    assert_eq!(run.pr_head_dedup_key.as_deref(), Some("acme/api:7:abc123"));
    assert_eq!(run.trigger_message_id, None);
    let again = sweep(&hub, 50).await;
    assert_eq!((&again["started"], &again["skipped_existing"]), (&json!(0), &json!(1)));
}

#[tokio::test]
async fn pending_and_unreadable_checks_are_told_apart() {
    let hub = hub(json!([rule(json!({}))])).await;
    hub.checks("abc123", json!([running("t")]));
    let pass = sweep(&hub, 50).await;
    assert_eq!((&pass["skipped_pending"], &pass["api_errors"]), (&json!(1), &json!(0)));
    hub.api.on(&format!("GET {REPO}/commits/abc123/check-runs"), 503, json!({}));
    let pass = sweep(&hub, 50).await;
    assert_eq!((&pass["skipped_pending"], &pass["api_errors"]), (&json!(0), &json!(1)));
    assert!(hub.started().is_empty());
}

#[tokio::test]
async fn an_unreadable_pull_request_does_not_stop_the_pass() {
    let hub = hub(json!([rule(json!({"update_types": ["patch"]}))])).await;
    hub.pulls(&[pull(), numbered(8, "second")]);
    hub.api.on(&format!("GET {REPO}/pulls/7"), 502, json!({}));
    hub.commit("second", "update-type: version-update:semver-patch");
    hub.checks("second", json!([check("t", "success")]));
    assert_eq!(sweep(&hub, 50).await["started"], 1);
    assert_eq!(hub.starter.requests()[0].state["trigger_payload"]["pr_number"], 8);
}

#[tokio::test]
async fn every_pull_request_has_its_turn_under_the_budget() {
    let hub = hub(json!([rule(json!({}))])).await;
    let pulls: Vec<_> = (1..=5).map(|n| numbered(n, &format!("sha{n}"))).collect();
    hub.pulls(&pulls);
    (1..=5).for_each(|n| hub.checks(&format!("sha{n}"), json!([check("t", "success")])));
    let first = sweep(&hub, 2).await;
    assert_eq!((&first["started"], &first["rate_limited"]), (&json!(2), &json!(true)));
    sweep(&hub, 2).await;
    sweep(&hub, 2).await;
    let mut numbers: Vec<_> =
        hub.starter.requests().iter().map(|r| r.state["trigger_payload"]["pr_number"].as_u64().unwrap()).collect();
    numbers.sort_unstable();
    assert_eq!(numbers, [1, 2, 3, 4, 5]);
}

#[tokio::test]
async fn pull_requests_no_rule_is_about_cost_nothing() {
    let hub = hub(json!([rule(json!({"repos": ["acme/api"], "authors": ["dependabot[bot]"]}))])).await;
    hub.connect(42, "acme", &["acme/other", "acme/api"]).await;
    let others: Vec<_> = (1..=5).map(|n| numbered(n, "x")).collect();
    hub.api.on("GET /repos/acme/other/pulls", 200, json!(others));
    let pass = sweep(&hub, 2).await;
    assert_eq!((&pass["started"], &pass["skipped_unmatched"]), (&json!(1), &json!(5)));
    assert_eq!(pass["rate_limited"], false);
}

#[tokio::test]
async fn the_order_of_rules_counts_as_for_events() {
    let blocker = json!({"name": "first", "events": ["check_run"], "action": "workflow", "workflow_id": "other"});
    let hub1 = hub(json!([blocker, rule(json!({}))])).await;
    sweep(&hub1, 50).await;
    assert!(hub1.started().is_empty());
    let hub2 = hub(json!([
        rule(json!({"name": "red", "conclusions": ["failure"], "workflow_id": "red"})),
        rule(json!({"name": "green", "conclusions": ["success"], "workflow_id": "green"})),
    ]))
    .await;
    let pass = sweep(&hub2, 50).await;
    assert_eq!((hub2.started(), &pass["gate_calls"]), (vec!["green".to_owned()], &json!(2)));
}

#[tokio::test]
async fn nothing_to_look_at() {
    let hub = hub(json!([])).await;
    assert_eq!(sweep(&hub, 1).await["summary"], "no enabled wait_for_all_checks rules");
    hub.policy(json!({"rules": [rule(json!({}))]})).await;
    hub.suspend(42).await;
    assert_eq!(sweep(&hub, 1).await["started"], 0);
    hub.github.remove_installation(42).await.unwrap();
    assert_eq!(sweep(&hub, 1).await["summary"], "no installations");
    let params = [("max_gate_evaluations".to_owned(), json!("many"))].into_iter().collect();
    assert!(hub.sweeper().run(params).await.is_err());
}

#[tokio::test]
async fn a_cancelled_run_is_started_again() {
    let hub = hub(json!([rule(json!({}))])).await;
    sweep(&hub, 50).await;
    hub.starter.runs.0.lock().unwrap()[0].status = carrier_core::model::RunStatus::Cancelled;
    assert_eq!(sweep(&hub, 50).await["started"], 1);
    assert_eq!(hub.starter.requests()[1].pr_head_dedup_key.as_deref(), Some("acme/api:7:abc123:retry1"));
    assert_eq!(sweep(&hub, 50).await["skipped_existing"], 1);
}

/// No event tells that a merge into the base branch made a conflict.
#[tokio::test]
async fn a_conflict_starts_a_rule_that_asks_for_it_whatever_the_checks_say() {
    for (option, started) in [(json!({"conclusions": ["failure"]}), 0), (json!({"on_conflict": true}), 1)] {
        let hub = hub(json!([rule(option)])).await;
        hub.checks("abc123", json!([running("t")]));
        let conflicting = with(pull(), json!({"mergeable": false}));
        hub.pulls(std::slice::from_ref(&conflicting));
        // The list does not say whether a pull request can be merged.
        let mut listed = conflicting;
        listed.as_object_mut().unwrap().remove("mergeable");
        hub.api.on(&format!("GET {REPO}/pulls"), 200, json!([listed]));
        assert_eq!(sweep(&hub, 50).await["started"], started);
        assert_eq!(sweep(&hub, 50).await["started"], 0, "once for each commit");
    }
}

#[tokio::test]
async fn forks_and_drafts_are_left_out_where_a_rule_says_so() {
    let fork = json!({"ref": "b", "sha": "abc123", "repo": {"full_name": "evil/api"}});
    let gone = json!({"ref": "b", "sha": "abc123", "repo": null});
    for (option, changes) in [
        ("skip_forks", json!({"head": fork})),
        ("skip_forks", json!({"head": gone})),
        ("skip_drafts", json!({"draft": true})),
    ] {
        for (skips, started) in [(true, 0), (false, 1)] {
            let hub = hub(json!([rule(json!({option: skips}))])).await;
            hub.pulls(&[with(pull(), changes.clone())]);
            assert_eq!(sweep(&hub, 50).await["started"], started, "{option} {changes}");
        }
    }
}

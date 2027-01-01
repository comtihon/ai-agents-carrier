use carrier_core::model::RunStatus;
use carrier_core::ports::MaintenanceJob;
use carrier_core::{json, Error, Value};

use super::*;
use crate::github::fixture::{check, pull, running, with, Hub, REPO};

const NEEDS_HUMAN: &str = "carrier-needs-human";

/// Like the shipped ones: it hears of checks, not of labels.
fn rule() -> Value {
    json!({"name": "fix", "events": ["check_run"], "pull_request": true, "authors": ["dependabot[bot]"],
           "exclude_labels": ["carrier-fixing", NEEDS_HUMAN], "wait_for_all_checks": true, "dedupe": "pr_head",
           "action": "workflow", "workflow_id": "fix", "restart_on_conflict": true, "skip_forks": true})
}

/// A review of every push, whose workflow no label stops.
fn review() -> Value {
    json!({"name": "review", "events": ["pull_request"], "actions": ["opened"], "action": "workflow",
           "workflow_id": "review", "dedupe": "pr_head"})
}

fn labelled(labels: &[&str]) -> Value {
    let labels: Vec<Value> = labels.iter().map(|name| json!({"name": name})).collect();
    with(pull(), json!({"labels": labels}))
}

fn person() -> Value {
    json!({"login": "ada", "type": "User"})
}

/// `sender` removed `label` in the given minute, and `pr` is what GitHub shows now.
async fn removes(hub: &Hub, delivery: &str, (sender, label, minute): (Value, &str, u32), pr: Value) -> Vec<Outcome> {
    let pr = with(pr, json!({"updated_at": format!("2026-12-29T10:{minute:02}:00Z")}));
    hub.pulls(std::slice::from_ref(&pr));
    let event = json!({
        "action": "unlabeled", "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
        "sender": sender, "label": {"name": label}, "pull_request": pr,
    });
    let mut outcomes = hub.deliver("pull_request", delivery, &event).await;
    // What rules that hear of labels made of it.
    outcomes.remove(0);
    outcomes
}

async fn removed(hub: &Hub, delivery: &str, minute: u32) -> Vec<Outcome> {
    removes(hub, delivery, (person(), NEEDS_HUMAN, minute), labelled(&[])).await
}

async fn checks_end(hub: &Hub, delivery: &str) {
    let event = json!({
        "action": "completed", "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
        "check_run": {"name": "test", "head_sha": "abc123", "status": "completed", "conclusion": "success",
                      "pull_requests": [{"number": 7, "base": {"ref": "staging"}, "head": {"ref": "b"}}]},
    });
    hub.deliver("check_run", delivery, &event).await;
}

fn ended(hub: &Hub, status: RunStatus) {
    hub.starter.runs.0.lock().unwrap().last_mut().unwrap().status = status;
}

/// Pull request 7 had a run under the first of these rules, which completed.
async fn decided_under(rules: Value) -> Hub {
    let hub = Hub::start().await;
    hub.policy(json!({"rules": rules, "auto_merge": {"base_branches": ["staging"]}})).await;
    hub.pulls(&[labelled(&[])]);
    checks_end(&hub, "first").await;
    assert_eq!(hub.started().len(), 1);
    ended(&hub, RunStatus::Completed);
    hub
}

async fn decided() -> Hub {
    decided_under(json!([rule()])).await
}

fn keys(hub: &Hub) -> Vec<String> {
    let keys = hub.starter.requests().into_iter().skip(1).filter_map(|r| r.pr_head_dedup_key);
    keys.map(|key| key.replace("acme/api:7:abc123", "head")).collect()
}

fn ran(rule: &str, run: &str) -> Vec<Outcome> {
    vec![Outcome::Workflow { rule: rule.into(), run: Ok(run.into()) }]
}

fn refused(rule: &str, why: &str) -> Vec<Outcome> {
    vec![Outcome::Workflow { rule: rule.into(), run: Err(why.into()) }]
}

async fn reconcile(hub: &Hub) -> Value {
    hub.reconciler().run(json!({"min_age_minutes": 0}).as_object().cloned().unwrap()).await.unwrap()
}

#[tokio::test]
async fn a_person_starts_the_workflow_again_for_a_head_that_had_its_run() {
    let hub = decided().await;
    checks_end(&hub, "second").await;
    assert_eq!(hub.started().len(), 1);

    assert_eq!(removed(&hub, "a", 1).await, ran("fix", "run-2"));
    assert_eq!(keys(&hub), ["head:again-20261229T100100Z"]);
    let state = hub.starter.requests().remove(1).state;
    assert_eq!(state["trigger_info"]["label_removed"], NEEDS_HUMAN);
    let event = &state["trigger_payload"];
    assert_eq!(
        (&event["event"], &event["sha"], &event["sender"]),
        (&json!("check_run"), &json!("abc123"), &json!("ada"))
    );
    assert!(event["all_check_runs"].is_array());

    ended(&hub, RunStatus::Completed);
    checks_end(&hub, "third").await;
    assert_eq!(hub.started().len(), 2, "that run has decided");
    assert_eq!(removed(&hub, "b", 9).await, ran("fix", "run-3"));
}

#[tokio::test]
async fn only_a_person_does() {
    let hub = decided().await;
    for (n, sender) in [
        json!({"login": "carrier-test[bot]", "type": "Bot"}),
        json!({"login": "carrier-ci-files[bot]", "type": "Bot"}),
        json!({"login": "renovate[bot]", "type": "Bot"}),
        json!({"login": "Copilot", "type": "Bot"}),
        json!({"login": "carrier-test[bot]", "type": "User"}),
        json!({"login": "ada"}),
        Value::Null,
    ]
    .into_iter()
    .enumerate()
    {
        let label = (sender.clone(), NEEDS_HUMAN, 1);
        assert_eq!(removes(&hub, &format!("d{n}"), label, labelled(&[])).await, [], "{sender}");
    }
    checks_end(&hub, "later").await;
    assert_eq!((hub.started().len(), reconcile(&hub).await["started"].clone()), (1, json!(0)));
    assert_eq!(removed(&hub, "a", 1).await, ran("fix", "run-2"));
}

#[tokio::test]
async fn one_removal_is_one_start() {
    let hub = decided().await;
    assert_eq!(removed(&hub, "a", 5).await, ran("fix", "run-2"));
    assert_eq!(removed(&hub, "b", 5).await, refused("fix", "duplicate"), "it runs");
    ended(&hub, RunStatus::Completed);
    assert_eq!(removed(&hub, "c", 5).await, refused("fix", "duplicate"));
    assert_eq!(removed(&hub, "d", 4).await, refused("fix", "duplicate"), "an older one that came late");
    let event = json!({"action": "unlabeled", "installation": {"id": 42}});
    let again = hub.router.accept("pull_request", Some("a"), &event).await.unwrap();
    assert_eq!(again, crate::github::Accepted::Duplicate);
}

#[tokio::test]
async fn two_labels_removed_at_once_are_one_start() {
    let hub = decided().await;
    // The other event is being looked at.
    let lock = "unlabeled:fix:acme/api:7:";
    assert!(hub.github.claims.claim(lock, LOCK).await.unwrap());
    assert_eq!(removed(&hub, "a", 1).await, refused("fix", "duplicate"));
    hub.github.claims.release(lock).await.unwrap();
    assert_eq!(removed(&hub, "b", 1).await, ran("fix", "run-2"));
    assert!(!hub.github.claims.is_held(lock).await.unwrap());
}

#[tokio::test]
async fn nothing_while_a_run_is_active_or_after_it() {
    let hub = decided().await;
    ended(&hub, RunStatus::WaitingApproval);
    assert_eq!(removed(&hub, "a", 1).await, refused("fix", "duplicate"));
    ended(&hub, RunStatus::Completed);
    checks_end(&hub, "later").await;
    assert_eq!(hub.started().len(), 1);
}

#[tokio::test]
async fn every_other_condition_still_holds() {
    let fork = json!({"ref": "b", "sha": "abc123", "repo": {"full_name": "eve/api"}});
    let main = json!({"ref": "main", "repo": {"full_name": "acme/api"}});
    for (changes, label, pr) in [
        (json!({}), NEEDS_HUMAN, labelled(&["Carrier-Fixing"])),
        (json!({}), "dependencies", labelled(&[])),
        (json!({}), "dependencies", labelled(&[NEEDS_HUMAN])),
        (json!({}), NEEDS_HUMAN, with(labelled(&[]), json!({"user": {"login": "ada"}}))),
        (json!({}), NEEDS_HUMAN, with(labelled(&[]), json!({"head": fork}))),
        (json!({}), NEEDS_HUMAN, with(labelled(&[]), json!({"state": "closed"}))),
        (json!({"branches": ["staging"]}), NEEDS_HUMAN, with(labelled(&[]), json!({"base": main}))),
        (json!({"skip_drafts": true}), NEEDS_HUMAN, with(labelled(&[]), json!({"draft": true}))),
        (
            json!({"update_types": ["patch"]}),
            NEEDS_HUMAN,
            with(labelled(&[]), json!({"title": "Bump a from 1.0.0 to 2.0.0"})),
        ),
        (json!({"labels": ["urgent"]}), NEEDS_HUMAN, labelled(&[])),
        (json!({"repos": ["acme/web"]}), NEEDS_HUMAN, labelled(&[])),
        (json!({"enabled": false}), NEEDS_HUMAN, labelled(&[])),
    ] {
        let hub = decided().await;
        hub.policy(json!({"rules": [with(rule(), changes.clone())]})).await;
        assert_eq!(removes(&hub, "a", (person(), label, 1), pr.clone()).await, [], "{changes} {label} {pr}");
        // Nor did it leave anything for later.
        hub.policy(json!({"rules": [rule()]})).await;
        hub.pulls(&[labelled(&[])]);
        checks_end(&hub, "later").await;
        assert_eq!(hub.started().len(), 1, "{changes} {label} {pr}");
    }
}

#[tokio::test]
async fn it_waits_for_the_checks_as_the_rule_says() {
    let hub = decided().await;
    hub.checks("abc123", json!([running("test")]));
    assert_eq!(removed(&hub, "a", 1).await, refused("fix", "checks still in progress"));
    hub.checks("abc123", json!([check("test", "success")]));
    checks_end(&hub, "later").await;
    assert_eq!(keys(&hub), ["head:again-20261229T100100Z"]);

    // The job does the same when that event gets lost.
    let hub = decided().await;
    hub.checks("abc123", json!([running("test")]));
    removed(&hub, "a", 1).await;
    hub.checks("abc123", json!([check("test", "success")]));
    assert_eq!(hub.sweeper().run(Default::default()).await.unwrap()["started"], 1);
}

#[tokio::test]
async fn a_conflict_needs_no_checks_and_its_limit_begins_afresh() {
    let hub = decided().await;
    let conflicting = || with(labelled(&[]), json!({"mergeable": false}));
    let base =
        |tip: &str| hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": tip}}));
    hub.pulls(&[conflicting()]);
    for (tip, started) in [("t1", 1), ("t2", 1), ("t3", 0)] {
        base(tip);
        assert_eq!(reconcile(&hub).await["conflicts_started"], started, "{tip}");
        ended(&hub, RunStatus::Completed);
    }

    hub.checks("abc123", json!([]));
    assert_eq!(removes(&hub, "a", (person(), NEEDS_HUMAN, 1), conflicting()).await, ran("fix", "run-4"));
    ended(&hub, RunStatus::Completed);
    for (tip, started) in [("t3", 1), ("t4", 1), ("t5", 0)] {
        base(tip);
        assert_eq!(reconcile(&hub).await["conflicts_started"], started, "{tip}");
        ended(&hub, RunStatus::Completed);
    }
    let again = "head:again-20261229T100100Z";
    let expected = [
        "head:conflict-t1",
        "head:conflict-t2",
        again,
        &format!("{again}:conflict-t3"),
        &format!("{again}:conflict-t4"),
    ];
    assert_eq!(keys(&hub), expected);
}

#[tokio::test]
async fn attempts_after_a_failure_begin_afresh_and_old_failures_are_history() {
    let hub = decided().await;
    ended(&hub, RunStatus::Failed);
    removed(&hub, "a", 1).await;
    ended(&hub, RunStatus::Completed);
    assert_eq!(reconcile(&hub).await["started"], 0, "the run before that failed");
    ended(&hub, RunStatus::Failed);
    for started in [1, 1, 0] {
        assert_eq!(reconcile(&hub).await["started"], started);
        ended(&hub, RunStatus::Failed);
    }
    let again = "head:again-20261229T100100Z";
    assert_eq!(keys(&hub), [again, &format!("{again}:retry1"), &format!("{again}:retry2")]);
}

#[tokio::test]
async fn a_start_that_was_refused_is_made_up_for() {
    let hub = decided().await;
    *hub.starter.refuse.lock().unwrap() = Some(Error::Unavailable("shutting down".into()));
    assert_eq!(removed(&hub, "a", 1).await, refused("fix", "not started"));
    *hub.starter.refuse.lock().unwrap() = None;
    checks_end(&hub, "later").await;
    assert_eq!(hub.started().len(), 2);
}

#[tokio::test]
async fn several_rules_are_asked_in_their_order() {
    let red = || with(rule(), json!({"name": "red", "conclusions": ["failure"]}));
    // Both start one workflow; the checks are green.
    let hub = decided_under(json!([red(), rule()])).await;
    let expected = [refused("red", "no matching conclusion"), ran("fix", "run-2")].concat();
    assert_eq!(removed(&hub, "a", 1).await, expected);

    // Rules that wait for different events each have their say.
    let other = with(review(), json!({"exclude_labels": [NEEDS_HUMAN]}));
    let hub = decided_under(json!([rule(), other])).await;
    assert_eq!(removed(&hub, "a", 1).await, [ran("fix", "run-2"), ran("review", "run-3")].concat());

    // The label did not keep that one away.
    let hub = decided_under(json!([rule(), review()])).await;
    assert_eq!(removed(&hub, "a", 1).await, ran("fix", "run-2"));

    // Nor a rule in front, which decides about these events.
    let hub = decided().await;
    let first = with(rule(), json!({"name": "first", "exclude_labels": [], "workflow_id": "first"}));
    for first in [first, json!({"name": "merge", "events": ["check_run"], "action": "auto_merge"})] {
        hub.policy(json!({"rules": [first, rule()], "auto_merge": {"base_branches": ["staging"]}})).await;
        assert_eq!(removed(&hub, &first["name"].to_string(), 1).await, []);
    }
    assert!(hub.merges().await.is_empty());
}

#[tokio::test]
async fn conclusions_count_without_waiting_for_all_checks_too() {
    let rule = with(rule(), json!({"wait_for_all_checks": false, "conclusions": ["failure"]}));
    for (conclusion, expected) in
        [("success", refused("fix", "no matching conclusion")), ("failure", ran("fix", "run-1"))]
    {
        let hub = Hub::start().await;
        hub.policy(json!({"rules": [rule]})).await;
        hub.checks("abc123", json!([check("test", conclusion)]));
        assert_eq!(removed(&hub, "a", 1).await, expected);
    }
}

/// Taking the label away is an answer, too.
#[tokio::test]
async fn a_run_that_asks_a_person_makes_room_for_the_new_one() {
    let hub = decided().await;
    ended(&hub, RunStatus::WaitingApproval);
    assert_eq!(removed(&hub, "a", 1).await, refused("fix", "duplicate"), "it waits for something else");
    let card = json!({"type": "stuck", "head_sha": "abc123"}).as_object().cloned().unwrap();
    hub.starter.cards.lock().unwrap().insert("run-1".into(), card);
    assert_eq!(removed(&hub, "b", 2).await, ran("fix", "run-2"));
    assert_eq!(hub.starter.runs.0.lock().unwrap()[0].status, RunStatus::Cancelled);
}

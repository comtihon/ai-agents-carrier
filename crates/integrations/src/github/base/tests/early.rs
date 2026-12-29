//! `retry_checks`: checks that failed before a step of the project ran.

use super::*;
use crate::github::base::notes::{wait_key, Wait};

const CHECKOUT: &str = "Run actions/checkout@v4";
const HOUR: i64 = 60;

fn steps(failed: &str) -> Value {
    json!([{"name": "Set up job", "conclusion": "success"}, {"name": failed, "conclusion": "failure"}])
}

fn runs(hub: &Hub, id: u64, steps: Value) {
    let job = json!({"run_id": 70, "conclusion": "failure", "steps": steps});
    hub.api.on(&format!("GET {REPO}/actions/jobs/{id}"), 200, job);
}

/// The checkout of `lint` failed `minutes` ago; `staging` passes it.
async fn broken_runner(minutes: i64) -> Hub {
    let hub = stale().await;
    hub.checks("tip", json!([job(5, "lint", "success", HOUR)]));
    hub.checks("abc123", json!([job(7, "lint", "failure", minutes)]));
    runs(&hub, 7, steps(CHECKOUT));
    changes(&hub, &["mcp/uv.lock"]);
    hub
}

fn changes(hub: &Hub, files: &[&str]) {
    let files: Vec<Value> = files.iter().map(|name| json!({"filename": name})).collect();
    hub.api.on(&format!("GET {REPO}/pulls/7/files"), 200, json!(files));
}

/// The answer, or `null` while the step waits.
async fn retry(hub: &Hub) -> Value {
    match step(hub, 7, json!({"operation": "retry_checks"})).await {
        Ok(NodeOutcome::Again { .. }) => Value::Null,
        outcome => result(outcome),
    }
}

async fn asked(hub: &Hub) -> usize {
    hub.api.calls(RETRY).await.len()
}

/// The attempts so far were made `minutes` earlier than they were.
async fn later(hub: &Hub, minutes: i64) {
    let (notes, key) = (hub.github.base_notes(), "early:acme/api:7:run-7:abc123");
    let mut asked: Vec<chrono::DateTime<Utc>> = notes.read(key).await.unwrap().unwrap();
    asked.iter_mut().for_each(|at| *at -= Duration::minutes(minutes));
    notes.write(key, &asked).await.unwrap();
}

#[tokio::test]
async fn a_checkout_that_failed_runs_again_after_a_pause() {
    let hub = broken_runner(1).await;
    assert_eq!((retry(&hub).await, asked(&hub).await), (Value::Null, 0));
    hub.checks("abc123", json!([job(7, "lint", "failure", 3)]));
    // GitHub shows the old result for a moment.
    assert_eq!((retry(&hub).await, retry(&hub).await, asked(&hub).await), (Value::Null, Value::Null, 1));
    hub.checks("abc123", json!([running("lint")]));
    assert_eq!(retry(&hub).await, Value::Null);
    hub.checks("abc123", json!([job(10, "lint", "success", 0)]));
    assert_eq!(retry(&hub).await["status"], "rerun");
    // Said once: what an agent asks afterwards is no matter of the runner.
    assert_eq!(retry(&hub).await["status"], "own");
    assert_eq!(asked(&hub).await, 1);
}

#[tokio::test]
async fn it_runs_again_three_times_with_longer_pauses_and_then_a_person_hears_why() {
    let hub = broken_runner(3).await;
    for (attempt, pause) in [(1, 10), (2, 30), (3, 0)] {
        assert_eq!((retry(&hub).await, asked(&hub).await), (Value::Null, attempt));
        later(&hub, pause - 1).await;
        hub.checks("abc123", json!([job(7, "lint", "failure", pause - 2)]));
        if pause > 0 {
            assert_eq!((retry(&hub).await, asked(&hub).await), (Value::Null, attempt), "too early");
            later(&hub, 2).await;
            hub.checks("abc123", json!([job(7, "lint", "failure", pause)]));
        }
    }
    let answer = retry(&hub).await;
    assert_eq!((&answer["status"], asked(&hub).await), (&json!("infrastructure"), 3), "{answer}");
    let reason = answer["reason"].as_str().unwrap();
    for part in ["`lint`", CHECKOUT, "3 times", "continues by itself"] {
        assert!(reason.contains(part), "{part}: {reason}");
    }
}

#[tokio::test]
async fn a_failure_of_the_project_is_none_of_the_runner() {
    let also = |more: Value| json!([job(7, "lint", "failure", HOUR), more]);
    for (failed, checks) in [
        ("Clippy", json!([job(7, "lint", "failure", HOUR)])),
        // One is enough, here a job nobody can read, a check of others and a cancelled one.
        (CHECKOUT, also(job(99, "test", "failure", HOUR))),
        (CHECKOUT, also(with(job(8, "scan", "failure", HOUR), json!({"app": {"slug": "other-ci"}})))),
        (CHECKOUT, json!([job(7, "lint", "cancelled", HOUR)])),
    ] {
        let hub = broken_runner(HOUR).await;
        runs(&hub, 7, steps(failed));
        hub.checks("abc123", checks.clone());
        assert_eq!(retry(&hub).await["status"], "own", "{failed} {checks}");
        assert!(hub.writes().await.is_empty());
    }
}

#[tokio::test]
async fn jobs_cancelled_next_to_it_and_a_lost_runner_count() {
    let hub = broken_runner(HOUR).await;
    hub.checks("abc123", json!([job(7, "lint", "failure", HOUR), job(8, "test", "cancelled", HOUR)]));
    runs(&hub, 7, json!([]));
    assert_eq!((retry(&hub).await, asked(&hub).await), (Value::Null, 1));
}

#[tokio::test]
async fn a_newer_base_branch_is_brought_in_unless_it_is_broken() {
    let hub = broken_runner(HOUR).await;
    hub.compared("tip", "abc123", 2);
    assert_eq!(retry(&hub).await["status"], "outdated");
    // Once; then the checks run again.
    let hub = broken_runner(HOUR).await;
    hub.compared("tip", "abc123", 2);
    hub.checks("tip", json!([job(5, "lint", "failure", 1)]));
    assert_eq!((retry(&hub).await, asked(&hub).await), (Value::Null, 1));
    assert!(hub.api.calls(OPEN).await.is_empty());
}

/// It may be the cause, with a version of an action that does not exist.
#[tokio::test]
async fn a_change_of_the_set_up_gets_one_attempt_and_then_an_agent() {
    for file in [".github/workflows/ci.yml", "models/.gitattributes", ".gitmodules"] {
        let hub = broken_runner(HOUR).await;
        changes(&hub, &["a", file]);
        assert_eq!((retry(&hub).await, asked(&hub).await), (Value::Null, 1));
        later(&hub, HOUR).await;
        hub.checks("abc123", json!([job(7, "lint", "failure", HOUR - 1)]));
        assert_eq!((retry(&hub).await["status"].clone(), asked(&hub).await), (json!("own"), 1), "{file}");
    }
}

#[tokio::test]
async fn without_the_permission_a_person_is_asked_at_once() {
    let hub = broken_runner(HOUR).await;
    granted(&hub, json!({"contents": "write", "actions": "read"}));
    let answer = retry(&hub).await;
    assert_eq!(answer["status"], "infrastructure");
    let reason = answer["reason"].as_str().unwrap();
    assert!(reason.contains("actions: write") && reason.contains(CHECKOUT), "{reason}");
}

/// The base branch passes later: nobody has to remove a label.
#[tokio::test]
async fn it_goes_on_when_the_base_branch_passes() {
    let hub = broken_on(Hub::start().await).await;
    hub.checks("abc123", json!([job(7, "lint", "failure", HOUR)]));
    runs(&hub, 7, steps(CHECKOUT));
    changes(&hub, &["a"]);
    hub.api.on(RETRY, 403, json!({"message": "Unable to retry this workflow run"}));
    assert_eq!(retry(&hub).await["status"], "infrastructure");
    let wait: Option<Wait> = hub.github.base_notes().read(&wait_key("acme/api", 7)).await.unwrap();
    assert!(wait.unwrap().asked);
    hub.pulls(&[blocked(7, "abc123", &["carrier-needs-human"])]);
    assert_eq!(reconcile(&hub).await["base_waits_released"], 0);
    hub.checks("tip", json!([job(6, "lint", "success", -1)]));
    assert_eq!(reconcile(&hub).await["base_waits_released"], 1);
    assert_eq!((started(&hub), removed(&hub, 7).await.contains(&"carrier-needs-human".to_owned())), (vec![7], true));
}

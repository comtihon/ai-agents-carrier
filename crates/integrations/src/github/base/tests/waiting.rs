//! Pull requests that wait: for a repair, which may end in several ways, or for
//! a person.

use carrier_core::ports::RunStarter;

use super::*;
use crate::github::base::notes::{fix_key, wait_key, Fix, Wait};

const LONG_AGO: i64 = 2 * 24 * 60;

async fn comments(hub: &Hub, number: u64) -> usize {
    hub.api.calls(&format!("POST {REPO}/issues/{number}/comments")).await.len()
}

async fn change_wait(hub: &Hub, change: impl FnOnce(&mut Wait)) {
    let notes = hub.github.base_notes();
    let mut wait: Wait = notes.read(&wait_key("acme/api", 7)).await.unwrap().unwrap();
    change(&mut wait);
    notes.save_wait(&wait).await.unwrap();
}

async fn waits_still(hub: &Hub) -> bool {
    hub.github.base_notes().read::<Wait>(&wait_key("acme/api", 7)).await.unwrap().is_some()
}

/// The first pull request fails `lint`, the second one `test`.
#[tokio::test]
async fn a_repair_is_about_the_checks_of_everybody_who_waits_for_it() {
    let hub = broken().await;
    fix(&hub, 7, "").await;
    opened(&hub, repair(json!({})), &["carrier-waiting"]);
    let red = |minutes| job(4, "test", "failure", minutes);
    hub.checks("def456", json!([job(9, "test", "failure", 1)]));
    hub.checks("tip", json!([job(6, "lint", "failure", 1), red(1)]));
    assert_eq!(fix(&hub, 8, "").await["status"], "waiting");
    reconcile(&hub).await;
    let request = hub.starter.requests().pop().unwrap();
    assert_eq!(request.state["trigger_payload"]["base_fix"]["checks"], json!(["lint", "test"]));

    // The first one can go on. The repair is still needed.
    hub.checks("tip", json!([job(6, "lint", "success", -1), red(1)]));
    assert_eq!(reconcile(&hub).await["base_waits_released"], 1);
    assert!(hub.api.calls(CLOSE).await.is_empty());
    hub.checks("tip", json!([job(6, "lint", "success", -1), job(4, "test", "success", -1)]));
    assert_eq!(reconcile(&hub).await["base_waits_released"], 1);
    assert_eq!(hub.api.calls(CLOSE).await.len(), 1);
    assert_eq!(started(&hub), [9, 7, 8]);
    assert!(labels(&hub, 7).await.is_empty() && labels(&hub, 8).await.is_empty());
}

/// Nobody decided against it, so nobody is asked.
#[tokio::test]
async fn a_repair_that_is_only_gone_lets_the_pull_request_try_again() {
    let hub = broken().await;
    fix(&hub, 7, "").await;
    hub.github.base_notes().forget(&fix_key("acme/api", "staging")).await.unwrap();
    assert_eq!(reconcile(&hub).await["base_waits_released"], 1);
    assert!(labels(&hub, 7).await.is_empty());
    assert_eq!(comments(&hub, 7).await, 0);
}

#[tokio::test]
async fn what_waits_is_remembered_while_it_is_open() {
    let hub = broken().await;
    fix(&hub, 7, "").await;
    opened(&hub, repair(json!({})), &["carrier-waiting"]);
    tokio::time::pause();
    for _ in 0..3 {
        change_wait(&hub, |wait| wait.kept = Utc::now() - Duration::minutes(LONG_AGO)).await;
        tokio::time::resume();
        reconcile(&hub).await;
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(20 * 24 * 3600)).await;
    }
    tokio::time::resume();
    assert!(waits_still(&hub).await);
    let known: Option<Fix> = hub.github.base_notes().read(&fix_key("acme/api", "staging")).await.unwrap();
    assert!(known.is_some());

    hub.pulls(&[with(blocked(7, "abc123", &[]), json!({"state": "closed"}))]);
    change_wait(&hub, |wait| wait.kept = Utc::now() - Duration::minutes(LONG_AGO)).await;
    reconcile(&hub).await;
    assert!(!waits_still(&hub).await);
}

/// A person repairs the base branch, where no checks run after a merge.
#[tokio::test]
async fn a_new_commit_without_checks_lets_it_try_again_for_a_limited_number_of_times() {
    let hub = broken().await;
    fix(&hub, 7, "").await;
    opened(&hub, repair(json!({"state": "closed"})), &["carrier-waiting"]);
    reconcile(&hub).await;
    assert_eq!(labels(&hub, 7).await, ["carrier-needs-human"]);
    hub.pulls(&[blocked(7, "abc123", &["carrier-needs-human"])]);
    let settled = |wait: &mut Wait| {
        let (sha, _) = wait.moved.take().unwrap();
        wait.moved = Some((sha, Utc::now() - Duration::minutes(6)));
    };
    for round in 0..4 {
        let (tip, head) = (format!("next{round}"), format!("head{round}"));
        moves(&hub, &tip, json!([]), &[]);
        // Its checks may be about to start.
        assert_eq!(reconcile(&hub).await["base_waits_released"], 0);
        assert_eq!(reconcile(&hub).await["base_waits_released"], 0);
        change_wait(&hub, settled).await;
        let released = reconcile(&hub).await["base_waits_released"].clone();
        assert_eq!(released, if round < 3 { json!(1) } else { json!(0) }, "{round}");
        if round < 3 {
            assert!(!waits_still(&hub).await);
            hub.starter.runs.0.lock().unwrap().iter_mut().for_each(|run| run.status = RunStatus::Completed);
            // It was brought up to date and is blocked again, by the same person's branch.
            hub.pulls(&[blocked(7, &head, &["carrier-needs-human"])]);
            hub.checks(&head, json!([job(7, "lint", "failure", 1)]));
            hub.compared(&tip, &head, 0);
            hub.checks(&tip, json!([job(6, "lint", "failure", 1)]));
            hub.api.on(&format!("GET {REPO}/git/commits/{tip}"), 200, json!({"tree": {"sha": "t"}}));
            hub.api.on(OPEN, 422, json!({"message": "not today"}));
            assert_eq!(fix(&hub, 7, "").await["status"], "person");
        }
    }
    assert_eq!(started(&hub), [7, 7, 7]);
    assert!(waits_still(&hub).await);
    // A check that is red there says that it does not help.
    moves(&hub, "red", json!([job(6, "lint", "failure", 0)]), &[]);
    assert_eq!(reconcile(&hub).await["base_waits_released"], 0);
}

/// GitHub does not know the new branch for a moment.
#[tokio::test]
async fn a_repair_github_refuses_at_first_is_opened_all_the_same() {
    let hub = broken().await;
    let refusal = json!({"message": "Validation Failed", "errors": [{"field": "head", "code": "invalid"}]});
    hub.api.on(OPEN, 422, refusal).then(OPEN, 201, repair(json!({})));
    assert_eq!(fix(&hub, 7, "").await["status"], "waiting");
    assert_eq!(hub.api.calls(OPEN).await.len(), 2);
    assert!(hub.api.calls("DELETE").await.is_empty());
}

#[tokio::test]
async fn a_refused_repair_says_why_and_leaves_no_branch() {
    let hub = broken().await;
    let errors = json!([{"field": "head", "code": "invalid"}, {"code": "custom", "message": "No commits"}, "odd"]);
    hub.api.on(OPEN, 422, json!({"message": "Validation Failed", "errors": errors}));
    let answer = fix(&hub, 7, "").await;
    assert_eq!(answer["status"], "person");
    let reason = answer["reason"].as_str().unwrap();
    assert!(reason.ends_with("Validation Failed (head invalid; No commits; odd)"), "{reason}");
    assert_eq!(hub.api.calls(OPEN).await.len(), 4);
    let deleted = hub.api.calls(&format!("DELETE {REPO}/git/refs/heads/carrier/")).await;
    assert_eq!(deleted.len(), 1, "{deleted:?}");
    // What exists already is not asked for again.
    hub.api.on(OPEN, 422, json!({"message": "Validation Failed", "errors": [{"message": "It already exists"}]}));
    fix(&hub, 7, "").await;
    assert_eq!(hub.api.calls(OPEN).await.len(), 5);
}

#[tokio::test]
async fn a_run_that_did_not_start_is_no_attempt() {
    use carrier_core::Error;
    let hub = broken().await;
    fix(&hub, 7, "").await;
    opened(&hub, repair(json!({})), &["carrier-waiting"]);
    *hub.starter.refuse.lock().unwrap() = Some(Error::Unavailable("shutting down".into()));
    for _ in 0..4 {
        assert_eq!(reconcile(&hub).await["errors"], 1);
    }
    *hub.starter.refuse.lock().unwrap() = None;
    assert_eq!(reconcile(&hub).await["base_repairs_started"], 1);
    assert!(labels(&hub, 9).await.is_empty());
    assert_eq!(hub.starter.requests()[0].state["trigger_info"]["base_fix"], 1);
}

/// Else the label says for good that nobody has to do anything.
#[tokio::test]
async fn what_carrier_stops_to_continue_is_handed_to_a_person() {
    let hub = broken().await;
    for round in 1..=4 {
        moves(&hub, "tip", json!([job(6, "lint", "failure", 1)]), &[]);
        hub.compared("tip", "abc123", 0);
        fix(&hub, 7, "").await;
        hub.pulls(&[blocked(7, "abc123", &["carrier-waiting"])]);
        hub.github.base_notes().forget(&fix_key("acme/api", "staging")).await.unwrap();
        change_wait(&hub, |wait| wait.asked = false).await;
        let released = reconcile(&hub).await["base_waits_released"].clone();
        assert_eq!(released, json!(i32::from(round < 4)), "{round}");
        hub.starter.runs.0.lock().unwrap().iter_mut().for_each(|run| run.status = RunStatus::Completed);
    }
    assert_eq!(labels(&hub, 7).await, ["carrier-needs-human"]);
    assert!(!waits_still(&hub).await);
}

/// Run 7 asks a person, because no repair could be opened.
async fn asking() -> Hub {
    let hub = broken().await;
    hub.api.on(OPEN, 422, json!({"message": "not today"}));
    assert_eq!(fix(&hub, 7, "").await["status"], "person");
    hub.pulls(&[blocked(7, "abc123", &["carrier-needs-human"])]);
    for run in hub.starter.runs.0.lock().unwrap().iter_mut().filter(|run| run.id == "run-7") {
        run.status = RunStatus::WaitingApproval;
        run.pr_head_dedup_key = Some("acme/api:7:abc123".into());
    }
    let card = object(json!({"type": "stuck", "head_sha": "abc123"}));
    hub.starter.cards.lock().unwrap().insert("run-7".into(), card);
    hub.checks("tip", json!([job(6, "lint", "success", -1)]));
    hub
}

#[tokio::test]
async fn an_answer_that_arrives_while_the_request_is_withdrawn_counts() {
    let hub = asking().await;
    *hub.starter.answers.lock().unwrap() = true;
    // More often than a head is started again: none of these counts.
    for _ in 0..4 {
        assert_eq!(reconcile(&hub).await["base_waits_released"], 0);
    }
    assert!(started(&hub).is_empty() && removed(&hub, 7).await.is_empty());
    *hub.starter.answers.lock().unwrap() = false;
    assert_eq!(reconcile(&hub).await["base_waits_released"], 1);
    // The name a rule would give its run, so that only one of them starts.
    assert_eq!(hub.starter.requests()[0].pr_head_dedup_key.as_deref(), Some("acme/api:7:abc123:retry1"));
    assert_eq!(removed(&hub, 7).await, ["carrier-waiting", "carrier-needs-human"]);
}

/// A token request, a plan: that run has something else to do first.
#[tokio::test]
async fn a_run_that_waits_for_something_else_is_left_alone() {
    let hub = asking().await;
    hub.starter.cards.lock().unwrap().insert("run-7".into(), object(json!({"plan": "Deploy?"})));
    assert_eq!(reconcile(&hub).await["base_waits_released"], 0);
    assert!(started(&hub).is_empty() && waits_still(&hub).await);
}

#[tokio::test]
async fn a_withdrawn_request_whose_run_did_not_start_is_made_up_for_once() {
    use carrier_core::Error;
    for is_started_by_a_rule in [false, true] {
        let hub = asking().await;
        *hub.starter.refuse.lock().unwrap() = Some(Error::Unavailable("shutting down".into()));
        // Checked before anything is withdrawn.
        assert_eq!(reconcile(&hub).await["base_waits_released"], 0);
        assert!(removed(&hub, 7).await.is_empty());
        *hub.starter.refuse.lock().unwrap() = None;
        // As if carrier stopped right after it was.
        assert!(hub.starter.withdraw("run-7", "").await.unwrap());
        if is_started_by_a_rule {
            let mut run = Run::new("by-rule", "fix", "GitHub");
            run.status = RunStatus::Completed;
            run.pr_head_dedup_key = Some("acme/api:7:abc123:retry1".into());
            hub.starter.runs.0.lock().unwrap().push(run);
        }
        let released = reconcile(&hub).await["base_waits_released"].clone();
        assert_eq!(released, i32::from(!is_started_by_a_rule));
        assert!(!waits_still(&hub).await);
    }
}

/// Removing the label started a run, so that one knows how things are.
#[tokio::test]
async fn a_wait_ends_when_a_person_let_the_workflow_begin_again() {
    let hub = broken().await;
    fix(&hub, 7, "").await;
    opened(&hub, repair(json!({"merged": true, "state": "closed"})), &[]);
    let claims = &hub.github.claims;
    let day = std::time::Duration::from_secs(24 * 3600);
    claims.note("again:fix:acme/api:7:abc123", "20261229T100100Z", day).await.unwrap();
    let mut run = Run::new("again", "fix", "GitHub");
    run.status = RunStatus::Completed;
    run.pr_head_dedup_key = Some("acme/api:7:abc123:again-20261229T100100Z".into());
    hub.starter.runs.0.lock().unwrap().push(run);
    assert_eq!(reconcile(&hub).await["base_waits_released"], 0);
    assert!(!waits_still(&hub).await);
}

use carrier_core::model::{Run, RunStatus};
use carrier_core::ports::MaintenanceJob;
use carrier_core::{json, Object, Value};
use carrier_graph::{NodeError, NodeOutcome};
use chrono::{Duration, Utc};

use super::*;

use crate::github::fixture::{check, installation, pull, running, with, Hub, REPO};
use crate::github::GitHubStep;
use crate::testing::{build, context, done, object};

mod early;
mod known;
mod waiting;

const RULE: &str = "carrier: dependency updates";
const RERUN: &str = "POST /repos/acme/api/actions/runs/50/rerun";
const RETRY: &str = "POST /repos/acme/api/actions/runs/70/rerun-failed-jobs";
const OPEN: &str = "POST /repos/acme/api/pulls";
const CLOSE: &str = "PATCH /repos/acme/api/pulls/9";

/// A job of GitHub Actions that ended so long ago.
fn job(id: u64, name: &str, conclusion: &str, minutes_ago: i64) -> Value {
    let at = (Utc::now() - Duration::minutes(minutes_ago)).to_rfc3339();
    with(check(name, conclusion), json!({"id": id, "completed_at": at}))
}

/// What run 50 runs: nothing but checks.
const CI: &str = "name: CI\non: [push, pull_request]\njobs:\n  lint:\n    steps:\n      - run: make lint\n";
const CI_PATH: &str = ".github/workflows/ci.yml";

const DAYS: i64 = 3 * 24 * 60;

/// Pull request `number` for `staging`.
fn blocked(number: u64, sha: &str, labels: &[&str]) -> Value {
    let labels: Vec<Value> = labels.iter().map(|name| json!({"name": name})).collect();
    let head = json!({"ref": format!("dependabot/{number}"), "sha": sha, "repo": {"full_name": "acme/api"}});
    let base = json!({"ref": "staging", "repo": {"full_name": "acme/api", "default_branch": "main"}});
    with(pull(), json!({"number": number, "head": head, "base": base, "labels": labels}))
}

fn repair(changes: Value) -> Value {
    let head = json!({"ref": "carrier/fix-base-tip-1", "sha": "merged", "repo": {"full_name": "acme/api"}});
    let url = "https://github.com/acme/api/pull/9";
    let ours = json!({"number": 9, "head": head, "labels": [], "html_url": url, "title": "Fix the failing checks",
                      "user": {"login": "carrier-test[bot]", "type": "Bot"}});
    with(with(pull(), ours), changes)
}

/// Pull requests 7 and 8 fail `lint`, which `staging` passed days ago. The job
/// there belongs to run 50, that of pull request 7 to run 70.
async fn stale() -> Hub {
    stale_on(Hub::start().await).await
}

async fn stale_on(hub: Hub) -> Hub {
    let ci = [(CI_PATH, "100644", CI)];
    hub.diverged(&[], &[], &ci);
    hub.files("main", &ci);
    for head in ["abc123", "def456"] {
        hub.compared("tip", head, 0);
    }
    hub.pulls(&[blocked(7, "abc123", &[]), blocked(8, "def456", &[])]);
    hub.checks("abc123", json!([job(7, "lint", "failure", 1), job(8, "test", "success", 1)]));
    hub.checks("def456", json!([job(9, "lint", "failure", 1)]));
    hub.checks("tip", json!([job(5, "lint", "success", DAYS)]));
    let jobs = json!({"jobs": [{"name": "lint", "conclusion": "success"}, {"name": "never", "conclusion": "skipped"}]});
    hub.api
        .on(&format!("GET {REPO}/git/ref/heads/main"), 200, json!({"object": {"sha": "main"}}))
        .on(&format!("GET {REPO}/actions/jobs/5"), 200, json!({"run_id": 50}))
        .on(&format!("GET {REPO}/actions/runs/50"), 200, json!({"path": CI_PATH, "name": "CI"}))
        .on(&format!("GET {REPO}/actions/jobs/7"), 200, json!({"run_id": 70}))
        .on(&format!("GET {REPO}/actions/runs/50/jobs"), 200, jobs)
        .on(RERUN, 201, json!({}))
        .on(RETRY, 201, json!({}))
        .on(&format!("POST {REPO}/git/refs"), 201, json!({}))
        .on(OPEN, 201, repair(json!({})))
        .on(&format!("GET {REPO}/pulls/9"), 200, repair(json!({})))
        .on(CLOSE, 200, json!({}));
    for number in [7, 8, 9] {
        hub.api
            .on(&format!("POST {REPO}/issues/{number}/labels"), 200, json!([]))
            .on(&format!("POST {REPO}/issues/{number}/comments"), 201, json!({"id": 1}))
            .on(&format!("DELETE {REPO}/issues/{number}/labels/carrier%2Dwaiting"), 200, json!([]))
            .on(&format!("DELETE {REPO}/issues/{number}/labels/carrier%2Dneeds%2Dhuman"), 200, json!([]));
    }
    hub
}

fn granted(hub: &Hub, permissions: Value) {
    hub.api.on("GET /app/installations/42", 200, with(installation(), json!({"permissions": permissions})));
}

async fn step(hub: &Hub, number: u64, changes: Value) -> Result<NodeOutcome, NodeError> {
    let config = with(json!({"id": "step", "type": "github"}), changes);
    let knows =
        json!([{"id": "s", "type": "switch", "routes": [{"when": "github_event.get('base_fix')", "next": "END"}]}]);
    let step = build(&GitHubStep::new(hub.github.clone(), hub.effects.clone()), config, knows).unwrap();
    let mut ctx = context(json!({
        "trigger_payload": {"repo": "acme/api", "pr_number": number, "installation_id": "42"},
        "trigger_info": {"rule": RULE},
    }));
    ctx.run_id = format!("run-{number}");
    step.run(ctx).await
}

fn result(outcome: Result<NodeOutcome, NodeError>) -> Value {
    done(outcome)["step"]["result"].clone()
}

async fn look(hub: &Hub, number: u64) -> Result<NodeOutcome, NodeError> {
    step(hub, number, json!({"operation": "check_base"})).await
}

async fn waits(hub: &Hub, number: u64) -> bool {
    matches!(look(hub, number).await, Ok(NodeOutcome::Again { .. }))
}

async fn status(hub: &Hub, number: u64) -> Value {
    result(look(hub, number).await)["status"].clone()
}

#[tokio::test]
async fn an_old_result_of_the_base_branch_is_asked_for_again_once_for_all() {
    let hub = stale().await;
    assert!(waits(&hub, 7).await && waits(&hub, 8).await && waits(&hub, 7).await);
    hub.checks("tip", json!([running("lint")]));
    assert!(waits(&hub, 7).await);
    assert_eq!(hub.api.calls(RERUN).await.len(), 1);
    hub.checks("tip", json!([job(6, "lint", "failure", 0)]));
    assert_eq!((status(&hub, 7).await, status(&hub, 8).await), (json!("broken"), json!("broken")));
    hub.checks("tip", json!([job(6, "lint", "success", 0)]));
    assert_eq!(status(&hub, 7).await, "healthy");
    assert_eq!(hub.api.calls(&format!("POST {REPO}/actions")).await.len(), 1);
}

#[tokio::test]
async fn nothing_runs_again_when_that_would_tell_nothing() {
    for (on_base, status_of) in [
        (json!([job(5, "lint", "success", 60)]), "healthy"),
        (json!([job(5, "lint", "failure", 60)]), "broken"),
        // New in the pull request.
        (json!([job(5, "test", "success", DAYS)]), "unknown"),
        (json!([with(job(5, "lint", "success", DAYS), json!({"app": {"slug": "other-ci"}}))]), "unknown"),
    ] {
        let hub = stale().await;
        hub.checks("tip", on_base.clone());
        assert_eq!(status(&hub, 7).await, status_of, "{on_base}");
        assert!(hub.writes().await.is_empty(), "{on_base}");
    }
    // One red check of its own is enough to repair the pull request.
    let hub = stale().await;
    hub.checks("abc123", json!([job(7, "lint", "failure", 1), job(8, "test", "failure", 1)]));
    hub.checks("tip", json!([job(5, "lint", "success", DAYS), job(4, "test", "success", 60)]));
    assert_eq!(status(&hub, 7).await, "healthy");
    assert!(hub.writes().await.is_empty());
}

#[tokio::test]
async fn without_the_permission_the_old_result_has_to_do() {
    let hub = stale().await;
    granted(&hub, json!({"contents": "write", "actions": "read"}));
    let answer = result(look(&hub, 7).await);
    assert_eq!(answer["status"], "unknown");
    assert!(answer["reason"].as_str().unwrap().contains("actions: write"), "{answer}");
    hub.checks("tip", json!([job(5, "lint", "failure", DAYS)]));
    assert_eq!(status(&hub, 7).await, "broken");
    assert!(hub.writes().await.is_empty());

    // GitHub keeps logs, and so runs, for a limited time.
    let hub = stale().await;
    hub.api.on(RERUN, 403, json!({"message": "Unable to re-run this workflow run"}));
    let answer = result(look(&hub, 7).await);
    assert_eq!(answer["status"], "unknown");
    assert!(answer["reason"].as_str().unwrap().contains("Unable to re-run"), "{answer}");
}

#[tokio::test]
async fn a_check_that_failed_by_chance_is_run_again_once() {
    let hub = stale().await;
    hub.checks("tip", json!([job(5, "lint", "failure", DAYS)]));
    assert!(waits(&hub, 7).await);
    hub.checks("tip", json!([job(6, "lint", "success", 0)]));
    assert!(waits(&hub, 7).await && waits(&hub, 7).await);
    assert_eq!(hub.api.calls(RETRY).await.len(), 1);
    let red = json!([job(10, "lint", "failure", -1)]);
    for (checks, expected) in
        [(json!([running("lint")]), "rerun"), (json!([check("lint", "success")]), "rerun"), (red, "healthy")]
    {
        hub.checks("abc123", checks);
        assert_eq!(status(&hub, 7).await, expected);
    }
    assert_eq!(hub.api.calls(RETRY).await.len(), 1);
}

#[tokio::test]
async fn the_wait_for_the_base_branch_ends() {
    let hub = stale().await;
    hub.checks("tip", json!([running("lint")]));
    let answer = result(step(&hub, 7, json!({"operation": "check_base", "wait_seconds": 0})).await);
    assert_eq!(answer["status"], "unknown");
    assert!(answer["reason"].as_str().unwrap().contains("did not finish"), "{answer}");
}

/// `staging` is broken, as everybody knows by now.
async fn broken() -> Hub {
    broken_on(Hub::start().await).await
}

async fn broken_on(hub: Hub) -> Hub {
    let hub = stale_on(hub).await;
    hub.checks("tip", json!([job(6, "lint", "failure", 1)]));
    hub.policy(json!({"rules": [rule()]})).await;
    for number in [7, 8] {
        let mut run = Run::new(format!("run-{number}"), "fix", "GitHub");
        run.status = RunStatus::Completed;
        run.state = object(json!({"trigger_info": {"rule": RULE}, "trigger_payload": {
            "repo": "acme/api", "pr_number": number, "installation_id": "42", "sha": "old"}}));
        hub.starter.runs.0.lock().unwrap().push(run);
    }
    hub
}

fn rule() -> Value {
    json!({"name": RULE, "events": ["check_run"], "pull_request": true, "authors": ["dependabot[bot]"],
           "exclude_labels": ["carrier-fixing", "carrier-needs-human"], "wait_for_all_checks": true,
           "dedupe": "pr_head", "action": "workflow", "workflow_id": "fix"})
}

async fn fix(hub: &Hub, number: u64, diagnosis: &str) -> Value {
    result(step(hub, number, json!({"operation": "fix_base", "diagnosis": diagnosis})).await)
}

/// `staging` is at `sha` now, which `heads` lack.
fn moves(hub: &Hub, sha: &str, checks: Value, heads: &[&str]) {
    hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": sha}}));
    hub.checks(sha, checks);
    heads.iter().for_each(|head| hub.compared(sha, head, 1));
}

/// What GitHub lists after the repair was opened.
fn opened(hub: &Hub, repair: Value, labels: &[&str]) {
    hub.pulls(&[blocked(7, "abc123", labels), blocked(8, "def456", labels), repair]);
}

async fn reconcile(hub: &Hub) -> Value {
    hub.reconciler().run(Object::new()).await.unwrap()
}

/// The numbers of the pull requests runs were started for.
fn started(hub: &Hub) -> Vec<u64> {
    hub.starter.requests().iter().map(|r| r.state["trigger_payload"]["pr_number"].as_u64().unwrap()).collect()
}

async fn labels(hub: &Hub, number: u64) -> Vec<Value> {
    let added = hub.api.bodies(&format!("POST {REPO}/issues/{number}/labels")).await;
    added.iter().map(|body| body["labels"][0].clone()).collect()
}

async fn removed(hub: &Hub, number: u64) -> Vec<String> {
    let prefix = format!("DELETE {REPO}/issues/{number}/labels/");
    hub.api.calls(&prefix).await.iter().map(|call| call[prefix.len()..].replace("%2D", "-")).collect()
}

#[tokio::test]
async fn one_pull_request_repairs_the_base_branch_for_all() {
    let hub = broken().await;
    let first = fix(&hub, 7, "```\nlib.rs:3 `x` @ada").await;
    assert_eq!((&first["status"], &first["number"]), (&json!("waiting"), &json!(9)));
    opened(&hub, repair(json!({})), &[]);
    assert_eq!(fix(&hub, 8, "").await, first);

    let bodies = hub.api.bodies(OPEN).await;
    assert_eq!((bodies.len(), &bodies[0]["base"]), (1, &json!("staging")));
    // Without reading contents GitHub does not find the branch of a private repository.
    let minted = hub.api.bodies("POST /app/installations/42/access_tokens").await;
    let opener = json!({"pull_requests": "write", "contents": "read"});
    assert!(minted.iter().any(|body| body["permissions"] == opener), "{minted:?}");
    let head = bodies[0]["head"].as_str().unwrap();
    assert!(head.starts_with(BRANCH), "{head}");
    let body = bodies[0]["body"].as_str().unwrap();
    assert!(body.contains("- lint") && body.contains("a person merges") && body.contains("#7"), "{body}");
    assert_eq!(body.matches("```").count(), 2, "an agent's text leaves its block: {body}");
    // Nothing is written to the base branch itself.
    let refs = hub.api.bodies(&format!("POST {REPO}/git/refs")).await;
    assert_eq!((refs.len(), &refs[0]["ref"]), (1, &json!(format!("refs/heads/{head}"))));
    assert!(!hub.writes().await.iter().any(|call| call.starts_with("PATCH") || call.starts_with("PUT")));
}

#[tokio::test]
async fn a_repair_is_not_opened_where_it_makes_no_sense() {
    let why = async |hub: &Hub| {
        let answer = fix(hub, 7, "it is not this").await;
        assert_eq!(answer["status"], "person", "{answer}");
        assert!(hub.api.calls(OPEN).await.is_empty());
        answer["reason"].as_str().unwrap().to_owned()
    };
    let hub = broken().await;
    hub.checks("tip", json!([job(6, "lint", "success", 1)]));
    // The pull request has everything `staging` has; else that is tried first.
    assert!(why(&hub).await.contains("staging passes the same checks"));

    let hub = broken().await;
    hub.checks("abc123", json!([check("lint", "success")]));
    assert!(why(&hub).await.contains("no check"));

    // A repair never causes another one.
    let hub = broken().await;
    hub.pulls(&[with(repair(json!({})), json!({"number": 7}))]);
    hub.checks("merged", json!([job(7, "lint", "failure", 1)]));
    assert!(why(&hub).await.contains("repairs the base branch itself"));

    // Neither does the update of a fork, unless only its branch looks so.
    let from = |owner: &str| {
        let head = json!({"ref": "carrier/upstream-sync-1", "sha": "abc123", "repo": {"full_name": owner}});
        with(blocked(7, "abc123", &[]), json!({ "head": head }))
    };
    let hub = broken().await;
    hub.pulls(&[from("acme/api")]);
    assert!(why(&hub).await.contains("brings a fork up to date"));
    assert_eq!(reconcile(&hub).await["base_waits_released"], 0);
    let hub = broken().await;
    hub.pulls(&[from("evil/api")]);
    assert_eq!(fix(&hub, 7, "").await["status"], "waiting");

    // The base branch is somebody's unfinished work.
    let hub = broken().await;
    let head = json!({"ref": "staging", "sha": "tip", "repo": {"full_name": "acme/api"}});
    hub.pulls(&[blocked(7, "abc123", &[]), with(pull(), json!({"number": 5, "head": head}))]);
    hub.api.on(&format!("GET {REPO}/branches/staging"), 200, json!({"protected": false}));
    assert!(why(&hub).await.contains("the pull request #5"));

    let hub = broken().await;
    granted(&hub, json!({"issues": "write", "contents": "read"}));
    assert!(why(&hub).await.contains("contents: write"));
}

/// Else its agents would work on the repair as on any other pull request.
#[tokio::test]
async fn a_workflow_that_does_not_know_repairs_cannot_ask_for_one() {
    let hub = Hub::start().await;
    let kind = GitHubStep::new(hub.github.clone(), hub.effects.clone());
    let built = |others: Value| build(&kind, json!({"id": "fix", "type": "github", "operation": "fix_base"}), others);
    let route = |when: &str| json!([{"id": "s", "type": "switch", "routes": [{"when": when, "next": "END"}]}]);
    for others in [json!([]), route("github_event['pr_author'] == 'x'"), json!([{"id": "base_fix", "type": "switch"}])]
    {
        let refused = built(others).err().unwrap().to_string();
        assert!(refused.contains("'fix'") && refused.contains("github_event.base_fix"), "{refused}");
    }
    for when in ["github_event.get('base_fix')", "github_event[\"base_fix\"]", "github_event.base_fix"] {
        assert!(built(route(when)).is_ok(), "{when}");
    }
}

/// The event of a check of `staging` itself.
async fn fix_branch(hub: &Hub, sha: &str) -> Value {
    let config = json!({"id": "step", "type": "github", "operation": "fix_base"});
    let knows =
        json!([{"id": "s", "type": "switch", "routes": [{"when": "github_event.get('base_fix')", "next": "END"}]}]);
    let step = build(&GitHubStep::new(hub.github.clone(), hub.effects.clone()), config, knows).unwrap();
    let mut ctx = context(json!({
        "trigger_payload": {"repo": "acme/api", "pr_number": null, "branch": "staging", "sha": sha,
                            "installation_id": "42"},
        "trigger_info": {"rule": RULE},
    }));
    ctx.run_id = "run-7".into();
    result(step.run(ctx).await)
}

#[tokio::test]
async fn a_red_branch_gets_its_repair_before_anybody_waits() {
    let hub = broken().await;
    assert_eq!(fix_branch(&hub, "older").await["status"], "outdated");
    hub.checks("tip", json!([job(6, "lint", "success", 1)]));
    assert_eq!(fix_branch(&hub, "tip").await["status"], "outdated");
    assert!(hub.writes().await.is_empty());

    hub.checks("tip", json!([job(6, "lint", "failure", 1)]));
    let first = fix_branch(&hub, "tip").await;
    assert_eq!((&first["status"], &first["number"]), (&json!("waiting"), &json!(9)));
    let body = hub.api.bodies(OPEN).await[0]["body"].as_str().unwrap().to_owned();
    assert!(body.contains("- lint") && body.contains("no commit helps") && !body.contains('#'), "{body}");
    opened(&hub, repair(json!({})), &[]);
    assert_eq!(fix_branch(&hub, "tip").await, first);
    reconcile(&hub).await;
    let event = hub.starter.requests().pop().unwrap().state["trigger_payload"].clone();
    assert_eq!((&event["pr_number"], &event["base_fix"]["from_branch"]), (&json!(9), &json!(true)));
    // Nobody waits for it, and it is closed once the branch works.
    hub.checks("tip", json!([job(6, "lint", "success", -1)]));
    assert_eq!(reconcile(&hub).await["base_waits_released"], 0);
    assert_eq!(hub.api.bodies(CLOSE).await, [json!({"state": "closed"})]);
}

#[tokio::test]
async fn a_pull_request_that_waits_shows_that_a_commit_is_needed() {
    let hub = broken().await;
    fix_branch(&hub, "tip").await;
    opened(&hub, repair(json!({})), &[]);
    assert_eq!(fix(&hub, 7, "lib.rs:3").await["number"], 9);
    // The branch is red once more: that takes nothing back.
    fix_branch(&hub, "tip").await;
    reconcile(&hub).await;
    let event = hub.starter.requests().pop().unwrap().state["trigger_payload"].clone();
    assert_eq!(event["base_fix"]["from_branch"], false);
    assert_eq!(hub.api.calls(OPEN).await.len(), 1);
}

#[tokio::test]
async fn repairs_are_bounded() {
    let hub = broken().await;
    let mut tips = ["tip", "tip2", "tip3", "tip4"].into_iter();
    tips.next();
    assert_eq!(fix(&hub, 7, "").await["status"], "waiting");
    // It was closed, and the branch is still where it was.
    hub.api.on(&format!("GET {REPO}/pulls/9"), 200, repair(json!({"state": "closed"})));
    let again = fix(&hub, 7, "").await;
    assert!(again["reason"].as_str().unwrap().contains("at this commit"), "{again}");
    let mut last = Value::Null;
    for tip in tips {
        hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": tip}}));
        hub.api.on(&format!("GET {REPO}/git/commits/{tip}"), 200, json!({"tree": {"sha": "t"}}));
        hub.checks(tip, json!([job(6, "lint", "failure", 1)]));
        last = fix(&hub, 7, "").await;
    }
    assert!(last["reason"].as_str().unwrap().contains("3 times within a week"), "{last}");
    assert_eq!(hub.api.calls(OPEN).await.len(), 3);
}

#[tokio::test]
async fn the_job_starts_the_repair_and_gives_up_after_some_attempts() {
    let hub = broken().await;
    fix(&hub, 7, "lib.rs:3 is too strict").await;
    opened(&hub, repair(json!({})), &["carrier-waiting"]);
    assert_eq!(reconcile(&hub).await["base_repairs_started"], 1);
    let request = hub.starter.requests().pop().unwrap();
    let event = &request.state["trigger_payload"];
    assert_eq!((request.workflow_id.as_str(), &event["pr_number"]), ("fix", &json!(9)));
    assert_eq!(event["base_fix"]["checks"], json!(["lint"]));
    assert_eq!(event["base_fix"]["start"], "merged");
    let brief = event["brief"].as_str().unwrap();
    assert!(brief.contains("Never disable") && brief.contains("lib.rs:3 is too strict"), "{brief}");

    // Not while it works, and not when it is through.
    assert_eq!(reconcile(&hub).await["base_repairs_started"], 0);
    let ends = |status| hub.starter.runs.0.lock().unwrap().last_mut().unwrap().status = status;
    ends(RunStatus::Completed);
    assert_eq!(reconcile(&hub).await["base_repairs_started"], 0);
    for _ in 0..2 {
        ends(RunStatus::Failed);
        assert_eq!(reconcile(&hub).await["base_repairs_started"], 1);
    }
    ends(RunStatus::Failed);
    assert_eq!(reconcile(&hub).await["base_repairs_started"], 0);
    assert_eq!((started(&hub), labels(&hub, 9).await), (vec![9, 9, 9], vec![json!("carrier-needs-human")]));
    // The person who is asked is asked there, once.
    opened(&hub, repair(json!({"labels": [{"name": "carrier-needs-human"}]})), &["carrier-waiting"]);
    reconcile(&hub).await;
    assert_eq!((labels(&hub, 9).await.len(), labels(&hub, 7).await), (1, vec![]));
}

#[tokio::test]
async fn blocked_pull_requests_go_on_after_the_merge() {
    let hub = broken().await;
    fix(&hub, 7, "").await;
    opened(&hub, repair(json!({})), &[]);
    fix(&hub, 8, "").await;
    let merged = repair(json!({"state": "closed", "merged": true, "merged_at": "2026-12-28T00:00:00Z"}));
    opened(&hub, merged, &["carrier-waiting"]);
    // Somebody asks for something else in the second one.
    hub.pulls(&[blocked(8, "def456", &["carrier-waiting", "carrier-needs-human"])]);
    assert_eq!(reconcile(&hub).await["base_waits_released"], 1);
    assert_eq!((started(&hub), removed(&hub, 7).await), (vec![7], vec!["carrier-waiting".to_owned()]));
    assert_eq!(hub.starter.requests()[0].state["trigger_payload"]["sha"], "abc123");
    assert!(removed(&hub, 8).await.is_empty());
    // When that is done, it goes on as well.
    hub.pulls(&[blocked(8, "def456", &["carrier-waiting"])]);
    assert_eq!(reconcile(&hub).await["base_waits_released"], 1);
    assert_eq!(reconcile(&hub).await["base_waits_released"], 0);
    assert_eq!(started(&hub), [7, 8]);
}

#[tokio::test]
async fn a_base_branch_somebody_else_repaired_needs_no_repair() {
    let hub = broken().await;
    fix(&hub, 7, "").await;
    opened(&hub, repair(json!({})), &["carrier-waiting"]);
    // Older than the repair: that is what misled everybody.
    hub.checks("tip", json!([job(6, "lint", "success", 10)]));
    assert_eq!(reconcile(&hub).await["base_waits_released"], 0);
    assert!(hub.api.calls(CLOSE).await.is_empty());
    hub.checks("tip", json!([job(6, "lint", "success", -1)]));
    assert_eq!(reconcile(&hub).await["base_waits_released"], 1);
    assert_eq!(hub.api.bodies(CLOSE).await, [json!({"state": "closed"})]);
    assert_eq!(removed(&hub, 7).await, ["carrier-waiting"]);
}

#[tokio::test]
async fn a_repair_that_was_closed_leaves_the_question_to_a_person() {
    let hub = broken().await;
    fix(&hub, 7, "").await;
    opened(&hub, repair(json!({"state": "closed"})), &["carrier-waiting"]);
    for _ in 0..2 {
        assert_eq!(reconcile(&hub).await["base_waits_released"], 0);
    }
    assert_eq!(labels(&hub, 7).await, ["carrier-needs-human"]);
    assert_eq!(hub.api.calls(&format!("POST {REPO}/issues/7/comments")).await.len(), 1);
    // Carrier set the label for this reason, so it takes it away.
    opened(&hub, repair(json!({"state": "closed"})), &["carrier-needs-human"]);
    hub.checks("tip", json!([job(6, "lint", "success", -1)]));
    assert_eq!(reconcile(&hub).await["base_waits_released"], 1);
    assert_eq!(removed(&hub, 7).await, ["carrier-waiting", "carrier-waiting", "carrier-needs-human"]);
    assert_eq!(started(&hub), [7]);
}

#[tokio::test]
async fn what_changed_meanwhile_is_not_started_again() {
    let rules = |changes: Value| json!({"rules": [with(rule(), changes)]});
    for (pull_request, policy) in [
        (with(blocked(7, "abc123", &[]), json!({"state": "closed"})), rules(json!({}))),
        (blocked(7, "abc123", &[]), rules(json!({"enabled": false}))),
        // Had a run of its own.
        (blocked(7, "newer", &[]), rules(json!({}))),
    ] {
        let hub = broken().await;
        fix(&hub, 7, "").await;
        hub.pulls(&[repair(json!({"state": "closed", "merged": true})), pull_request.clone()]);
        hub.policy(policy).await;
        let mut run = Run::new("other", "fix", "");
        (run.status, run.pr_head_dedup_key) = (RunStatus::Completed, Some("acme/api:7:newer".into()));
        hub.starter.runs.0.lock().unwrap().push(run);
        assert_eq!(reconcile(&hub).await["base_waits_released"], 0, "{pull_request}");
        assert!(started(&hub).is_empty() && removed(&hub, 7).await.is_empty(), "{pull_request}");
    }
}

#[tokio::test]
async fn no_rule_takes_a_repair_and_nobody_can_pretend_to_be_one() {
    let hub = Hub::start().await;
    let event = |pull_request: Value| {
        json!({"action": "opened", "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
               "pull_request": pull_request})
    };
    hub.policy(json!({"rules": [{"name": "all", "action": "workflow", "workflow_id": "w"}]})).await;
    hub.deliver("pull_request", "1", &event(repair(json!({})))).await;
    assert!(hub.started().is_empty());
    // The event of a check does not say who opened the pull request.
    hub.pulls(&[repair(json!({}))]);
    let check_run = json!({
        "action": "completed", "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
        "check_run": {"name": "test", "head_sha": "merged", "status": "completed", "conclusion": "failure",
                      "pull_requests": [{"number": 9, "base": {"ref": "staging"}, "head": {"ref": "carrier/fix-base-tip-1"}}]},
    });
    hub.deliver("check_run", "2", &check_run).await;
    assert!(hub.started().is_empty());
    let pretended = repair(json!({"user": {"login": "ada", "type": "User"}}));
    hub.pulls(std::slice::from_ref(&pretended));
    hub.deliver("pull_request", "3", &event(pretended)).await;
    assert_eq!(hub.started(), ["w"]);
}

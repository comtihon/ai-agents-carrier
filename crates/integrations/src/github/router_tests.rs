use carrier_core::model::RunStatus;

use super::*;
use crate::github::fixture::{check, pull, running, with, Hub, REPO};

const PATCH: &str =
    "Bump\n\n---\nupdated-dependencies:\n- dependency-name: httpx\n  update-type: version-update:semver-patch\n";

fn check_run(changes: Value) -> Value {
    let run = json!({
        "name": "cloud-build", "head_sha": "abc123", "status": "completed", "conclusion": "failure",
        "app": {"slug": "google-cloud-build"}, "check_suite": {"head_branch": "staging"},
        "pull_requests": [{"number": 7, "base": {"ref": "staging"}, "head": {"ref": "b"}}],
    });
    json!({
        "action": "completed", "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
        "sender": {"login": "cloud-build[bot]"}, "check_run": with(run, changes),
    })
}

fn green() -> Value {
    check_run(json!({"conclusion": "success"}))
}

fn red() -> Value {
    check_run(json!({}))
}

fn auto_merge() -> Value {
    json!({"base_branches": ["staging"]})
}

fn merge_rule() -> Value {
    json!({"name": "merge", "events": ["check_run"], "conclusions": ["success"], "update_types": ["patch", "minor"],
           "action": "auto_merge"})
}

fn fix_rule() -> Value {
    json!({"name": "fix", "events": ["check_run"], "conclusions": ["failure"], "pull_request": true,
           "action": "workflow", "workflow_id": "fix-pr"})
}

fn head_rule() -> Value {
    with(fix_rule(), json!({"conclusions": [], "dedupe": "pr_head"}))
}

fn wait_rule() -> Value {
    with(head_rule(), json!({"wait_for_all_checks": true, "wait_exclude_checks": ["carrier-bot"]}))
}

fn started(rule: &str, run: &str) -> Vec<Outcome> {
    vec![Outcome::Workflow { rule: rule.into(), run: Ok(run.into()) }]
}

fn refused(rule: &str, why: &str) -> Vec<Outcome> {
    vec![Outcome::Workflow { rule: rule.into(), run: Err(why.into()) }]
}

async fn hub(rules: Value) -> Hub {
    let hub = Hub::start().await;
    hub.policy(json!({"rules": rules, "auto_merge": auto_merge()})).await;
    hub
}

#[tokio::test]
async fn a_green_patch_is_merged_at_its_head_once_per_delivery() {
    let hub = hub(json!([merge_rule(), fix_rule()])).await;
    hub.commit("abc123", PATCH);
    let outcome = hub.deliver("check_run", "same", &green()).await;
    assert_eq!(outcome, [Outcome::Merge { rule: "merge".into(), merged: Ok("abc123".into()) }]);
    assert_eq!(hub.merges().await, [json!({"sha": "abc123", "merge_method": "squash"})]);
    let again = hub.router.accept("check_run", Some("same"), &green()).await.unwrap();
    assert_eq!(again, Accepted::Duplicate);
    assert!(hub.started().is_empty());
}

#[tokio::test]
async fn a_major_update_is_escalated_although_the_title_says_patch() {
    let major = json!({"name": "major", "events": ["check_run"], "update_types": ["major"], "action": "workflow",
                       "workflow_id": "review-major"});
    let hub = hub(json!([merge_rule(), major])).await;
    hub.commit("abc123", &PATCH.replace("semver-patch", "semver-major"));
    assert_eq!(hub.deliver("check_run", "d", &green()).await, started("major", "run-1"));
    // An auto_merge rule without a filter meets the guard instead.
    hub.policy(json!({"rules": [{"name": "all", "action": "auto_merge"}], "auto_merge": auto_merge()})).await;
    let outcome = hub.deliver("check_run", "e", &green()).await;
    assert_eq!(
        outcome,
        [Outcome::Merge { rule: "all".into(), merged: Err("a major update is not auto-merged".into()) }]
    );
    assert!(hub.merges().await.is_empty());
}

#[tokio::test]
async fn a_started_run_gets_the_event() {
    let hub = hub(json!([merge_rule(), fix_rule()])).await;
    assert_eq!(hub.deliver("check_run", "d-2", &red()).await, started("fix", "run-1"));
    let run = hub.starter.requests().remove(0);
    assert_eq!(run.workflow_id, "fix-pr");
    assert_eq!(run.trigger_message_id.as_deref(), Some("github/d-2/fix/7"));
    assert!(run.user_request.contains("acme/api#7"));
    assert_eq!(run.state["trigger_payload"]["pr_author"], "dependabot[bot]");
    assert_eq!(run.state["trigger_payload"]["pr_number"], 7);
    assert_eq!(run.state["trigger_info"]["source"], "github");
    assert_eq!(run.state["trigger_info"]["rule"], "fix");
    assert_eq!(run.pr_head_dedup_key, None);
}

#[tokio::test]
async fn one_run_per_pull_request_and_commit_and_failures_may_be_repeated() {
    let hub = hub(json!([fix_rule()])).await;
    *hub.starter.refuse.lock().unwrap() = Some(Error::Conflict("disabled".into()));
    assert_eq!(hub.deliver("check_run", "a", &red()).await, refused("fix", "not started"));
    *hub.starter.refuse.lock().unwrap() = None;
    assert_eq!(hub.deliver("check_run", "b", &red()).await, started("fix", "run-1"));
    assert_eq!(hub.deliver("check_run", "c", &red()).await, refused("fix", "duplicate"));
    let next = check_run(json!({"head_sha": "new-sha"}));
    assert_eq!(hub.deliver("check_run", "d", &next).await, started("fix", "run-2"));
}

#[tokio::test]
async fn a_head_gets_one_run_ever_and_a_pull_request_one_at_a_time() {
    let hub = hub(json!([head_rule()])).await;
    assert_eq!(hub.deliver("check_run", "a", &red()).await, started("fix", "run-1"));
    assert_eq!(hub.starter.requests()[0].pr_head_dedup_key.as_deref(), Some("acme/api:7:abc123"));
    let next = check_run(json!({"head_sha": "new"}));
    assert_eq!(hub.deliver("check_run", "b", &next).await, refused("fix", "duplicate"));
    hub.starter.runs.0.lock().unwrap()[0].status = RunStatus::Completed;
    assert_eq!(hub.deliver("check_run", "c", &red()).await, refused("fix", "duplicate"));
    assert_eq!(hub.deliver("check_run", "d", &next).await, started("fix", "run-2"));
    // The run store decides when two events pass the check together.
    hub.starter.runs.0.lock().unwrap().clear();
    assert_eq!(hub.deliver("check_run", "e", &red()).await, refused("fix", "not started"));
}

#[tokio::test]
async fn a_branch_event_falls_back_to_the_window() {
    let hub = hub(json!([with(head_rule(), json!({"pull_request": null}))])).await;
    let branch = check_run(json!({"pull_requests": []}));
    assert_eq!(hub.deliver("check_run", "a", &branch).await, started("fix", "run-1"));
    assert_eq!(hub.starter.requests()[0].pr_head_dedup_key, None);
    assert_eq!(hub.deliver("check_run", "b", &branch).await, refused("fix", "duplicate"));
}

#[tokio::test]
async fn waiting_for_all_checks() {
    let done = || vec![check("lint", "success"), check("test", "failure")];
    let app = |slug: &str| with(running("own"), json!({"app": {"slug": slug}}));
    let none = json!({"state": "pending", "total_count": 0, "statuses": []});
    let pending = json!({"state": "pending", "total_count": 1, "statuses": [{"state": "pending"}]});
    // The aggregate says pending although every context is done.
    let settled = json!({"state": "pending", "total_count": 1, "statuses": [{"state": "error"}]});
    let short = json!({"state": "success", "total_count": 2, "statuses": [{"state": "success"}]});
    for (runs, status, reason) in [
        (done(), none.clone(), None),
        (done(), settled, None),
        ([done(), vec![app("carrier-bot")]].concat(), none.clone(), None),
        ([done(), vec![app("Carrier-Test")]].concat(), none.clone(), None),
        ([done(), vec![running("slow")]].concat(), none.clone(), Some("checks still in progress")),
        (vec![], none.clone(), Some("no checks reported")),
        (vec![check("lint", "success")], none, Some("no matching conclusion")),
        (done(), pending, Some("commit status pending")),
        (done(), short, Some("commit status incomplete")),
    ] {
        let hub = hub(json!([with(wait_rule(), json!({"conclusions": ["failure"]}))])).await;
        hub.checks("abc123", json!(runs));
        hub.status("abc123", status);
        hub.api.on(&format!("GET {REPO}/commits/abc123/status?per_page=100&page=2"), 200, json!({"statuses": []}));
        // The last check to finish may have been a skipped one.
        let outcome = hub.deliver("check_run", "d", &check_run(json!({"conclusion": "skipped"}))).await;
        match reason {
            Some(reason) => assert_eq!(outcome, refused("fix", reason)),
            None => {
                assert_eq!(outcome, started("fix", "run-1"));
                let state = &hub.starter.requests()[0].state;
                assert_eq!(state["trigger_payload"]["all_check_runs"], json!(runs));
            }
        }
    }
}

#[tokio::test]
async fn later_pages_of_commit_statuses_count() {
    let hub = hub(json!([wait_rule()])).await;
    let page = |n: usize| json!({"total_count": 150, "statuses": vec![json!({"state": "success"}); n]});
    hub.status("abc123", page(100));
    let mut second = page(50);
    second["statuses"][40]["state"] = json!("pending");
    let path = format!("GET {REPO}/commits/abc123/status?per_page=100&page=2");
    hub.api.on(&path, 200, second);
    assert_eq!(hub.deliver("check_run", "a", &red()).await, refused("fix", "commit status pending"));
    hub.api.on(&path, 200, page(50));
    assert_eq!(hub.deliver("check_run", "b", &red()).await, started("fix", "run-1"));
}

#[tokio::test]
async fn the_gate_fails_closed_and_is_not_asked_for_known_heads() {
    let hub = hub(json!([wait_rule()])).await;
    let checks = format!("GET {REPO}/commits/abc123/check-runs");
    hub.api.on(&checks, 503, json!({}));
    assert_eq!(hub.deliver("check_run", "a", &red()).await, refused("fix", "api error listing checks"));
    hub.checks("abc123", json!([check("lint", "success")]));
    hub.deliver("check_run", "b", &red()).await;
    let asked = hub.api.calls(&checks).await.len();
    assert_eq!(hub.deliver("check_run", "c", &red()).await, refused("fix", "duplicate"));
    assert_eq!(hub.api.calls(&checks).await.len(), asked);
}

#[tokio::test]
async fn a_wait_rule_about_other_conclusions_leaves_the_event_to_the_next_rule() {
    let rules = json!([
        with(wait_rule(), json!({"name": "red", "conclusions": ["failure"], "workflow_id": "fix-red"})),
        with(wait_rule(), json!({"name": "green", "conclusions": ["success"], "workflow_id": "adapt-green"})),
    ]);
    let ok = check("lint", "success");
    for (runs, expected) in [
        (json!([ok, ok]), started("green", "run-1")),
        (json!([ok, check("test", "failure")]), started("red", "run-1")),
        (json!([ok, running("test")]), refused("red", "checks still in progress")),
    ] {
        let hub = hub(rules.clone()).await;
        hub.checks("abc123", runs);
        assert_eq!(hub.deliver("check_run", "d", &green()).await, expected);
    }
}

#[tokio::test]
async fn deliveries_nobody_routes() {
    let hub = hub(json!([fix_rule()])).await;
    let ignored = |reason: &str| Accepted::Ignored { reason: reason.into() };
    let accept = |event: &'static str, payload: Value| {
        let router = hub.router.clone();
        async move { router.accept(event, None, &payload).await.unwrap() }
    };
    assert_eq!(accept("ping", json!({})).await, Accepted::Pong);
    assert_eq!(accept("star", json!({})).await, ignored("event 'star' is not handled"));
    let stranger = with(red(), json!({"installation": {"id": 999}}));
    let unknown = ignored("installation not connected to carrier");
    assert_eq!(accept("check_run", stranger).await, unknown);
    assert_eq!(accept("check_run", with(red(), json!({"action": "created"}))).await, ignored("nothing to route"));
    let sync =
        json!({"action": "added", "installation": {"id": 42}, "repositories_added": [{"full_name": "acme/web"}]});
    let synced = accept("installation_repositories", sync).await;
    assert_eq!(json!(synced), json!({"status": "synced", "result": "repositories_added"}));
    let repositories = hub.github.installation(42).await.unwrap().unwrap().details.repositories;
    assert_eq!(repositories, ["acme/api", "acme/web"]);
    hub.suspend(42).await;
    assert_eq!(accept("check_run", red()).await, unknown);
}

fn issue_event(kind: &str, number: u64, comment: Option<u64>, author: &str) -> Value {
    let issue = json!({"number": number, "title": "t", "state": "open", "user": {"login": "alice"},
                       "labels": [{"name": "carrier"}]});
    let mut payload = json!({"action": kind, "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
                             "sender": {"login": author}, "issue": issue});
    if let Some(id) = comment {
        payload["comment"] = json!({"id": id, "body": "fix", "user": {"login": author}});
    }
    payload
}

#[tokio::test]
async fn one_run_per_issue_and_per_comment_and_none_for_carriers_own() {
    let hub = hub(json!([
        {"name": "issue", "events": ["issues"], "action": "workflow", "workflow_id": "issue"},
        {"name": "cmd", "events": ["issue_comment"], "action": "workflow", "workflow_id": "cmd"},
    ]))
    .await;
    assert_eq!(hub.deliver("issues", "1", &issue_event("opened", 12, None, "alice")).await, started("issue", "run-1"));
    let labelled = issue_event("labeled", 12, None, "alice");
    assert_eq!(hub.deliver("issues", "2", &labelled).await, refused("issue", "duplicate"));
    hub.deliver("issues", "3", &issue_event("opened", 13, None, "alice")).await;
    let comment = |id| issue_event("created", 12, Some(id), "bob");
    assert_eq!(hub.deliver("issue_comment", "4", &comment(1)).await, started("cmd", "run-3"));
    assert_eq!(hub.deliver("issue_comment", "5", &comment(2)).await, started("cmd", "run-4"));
    assert_eq!(hub.deliver("issue_comment", "6", &comment(2)).await, refused("cmd", "duplicate"));
    let own = issue_event("created", 12, Some(3), "carrier-test[bot]");
    let answer = hub.router.accept("issue_comment", Some("7"), &own).await.unwrap();
    assert_eq!(answer, Accepted::Ignored { reason: "caused by carrier's own GitHub App".into() });
}

#[tokio::test]
async fn a_failed_delivery_can_be_redelivered() {
    let hub = hub(json!([fix_rule()])).await;
    // An override that cannot be read fails the first attempt.
    let mut broken = red();
    broken["issue"] = json!({"number": 1});
    let doc = hub.settings.0.lock().unwrap().get("github").cloned().unwrap();
    hub.settings.0.lock().unwrap().get_mut("github").unwrap().fields.insert("api_url".into(), json!("ftp://x"));
    hub.github.main.invalidate().await;
    let comment = issue_event("created", 1, Some(1), "bob");
    assert!(hub.router.accept("issue_comment", Some("d"), &comment).await.is_err());
    hub.settings.0.lock().unwrap().insert("github".into(), doc);
    hub.github.main.invalidate().await;
    let again = hub.router.accept("issue_comment", Some("d"), &comment).await.unwrap();
    assert_eq!(again, Accepted::Accepted { subjects: 1 });
}

#[tokio::test]
async fn a_failed_run_gets_another_attempt_while_the_pull_request_needs_it() {
    use carrier_core::ports::MaintenanceJob;
    let hub = hub(json!([with(head_rule(), json!({"exclude_labels": ["needs_human"]}))])).await;
    hub.deliver("check_run", "a", &red()).await;
    let job = hub.reconciler();
    let params = json!({"min_age_minutes": 0}).as_object().cloned().unwrap();
    let pass = || async { job.run(params.clone()).await.unwrap()["started"].clone() };
    let fail = || hub.starter.runs.0.lock().unwrap().iter_mut().for_each(|r| r.status = RunStatus::Failed);
    assert_eq!(pass().await, 0, "still running");
    fail();
    // Handed to a person.
    hub.pulls(&[with(pull(), json!({"labels": [{"name": "needs_human"}]}))]);
    assert_eq!(pass().await, 0);
    hub.pulls(&[pull()]);
    assert_eq!(job.run(Object::new()).await.unwrap()["examined"], 0, "too recent");
    assert_eq!(pass().await, 1);
    let retry = hub.starter.requests().remove(1);
    assert_eq!(retry.pr_head_dedup_key.as_deref(), Some("acme/api:7:abc123:retry1"));
    assert_eq!(retry.state["trigger_info"]["retry_of"], "run-1");
    assert_eq!(pass().await, 0, "the retry runs");
    fail();
    assert_eq!(pass().await, 1);
    fail();
    assert_eq!(pass().await, 0, "two attempts are enough");
}

#[tokio::test]
async fn a_cancelled_run_leaves_the_head_open() {
    let hub = hub(json!([head_rule()])).await;
    let set = |status| hub.starter.runs.0.lock().unwrap().iter_mut().for_each(|r| r.status = status);
    let keys = || hub.starter.requests().into_iter().filter_map(|r| r.pr_head_dedup_key).collect::<Vec<_>>();
    hub.deliver("check_run", "a", &red()).await;
    for done in [RunStatus::Completed, RunStatus::Failed] {
        set(done);
        hub.deliver("check_run", &format!("{done:?}"), &red()).await;
        assert_eq!(keys().len(), 1, "{done:?} runs have dealt with the head");
    }
    for attempt in 1..=4 {
        set(RunStatus::Cancelled);
        hub.deliver("check_run", &format!("again-{attempt}"), &red()).await;
        hub.deliver("check_run", &format!("double-{attempt}"), &red()).await;
    }
    let expected = ["", ":retry1", ":retry2", ":retry3"].map(|suffix| format!("acme/api:7:abc123{suffix}"));
    assert_eq!(keys(), expected, "one run at a time, and not for ever");
}

#[tokio::test]
async fn a_later_attempt_that_got_through_ends_the_retries() {
    use carrier_core::ports::MaintenanceJob;
    let hub = hub(json!([head_rule()])).await;
    hub.deliver("check_run", "a", &red()).await;
    let pass = || async {
        hub.reconciler().run(json!({"min_age_minutes": 0}).as_object().cloned().unwrap()).await.unwrap()["started"]
            .clone()
    };
    let set = |index: usize, status| hub.starter.runs.0.lock().unwrap()[index].status = status;
    set(0, RunStatus::Failed);
    assert_eq!(pass().await, 1);
    set(1, RunStatus::Completed);
    assert_eq!(pass().await, 0);
    assert_eq!(hub.starter.requests().len(), 2);
}

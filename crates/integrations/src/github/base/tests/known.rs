//! What is known about the base branch, compared with what the pull request has.

use super::*;

async fn look_result(hub: &Hub, number: u64) -> Value {
    result(look(hub, number).await)
}

/// The base branch was repaired by a merge with a workflow's token, which
/// starts no checks, while a run looked at the pull request.
#[tokio::test]
async fn a_pull_request_that_lacks_the_new_base_is_brought_up_to_date_once() {
    for checks in [json!([]), json!([job(6, "lint", "success", 1)])] {
        let hub = stale().await;
        moves(&hub, "tip2", checks, &["abc123", "newer"]);
        // The second time, the first answer got lost.
        for _ in 0..2 {
            let answer = look_result(&hub, 7).await;
            assert_eq!(answer["status"], "outdated");
            assert!(answer["reason"].as_str().unwrap().contains("lacks commits of staging"), "{answer}");
        }
        // It did not help, and the branch moved again.
        hub.pulls(&[blocked(7, "newer", &[])]);
        hub.checks("newer", json!([job(7, "lint", "failure", 1)]));
        assert_ne!(status(&hub, 7).await, "outdated");
        assert!(hub.writes().await.is_empty());
    }
    // One that is known to be broken helps nobody.
    let hub = stale().await;
    moves(&hub, "tip2", json!([job(6, "lint", "failure", 1)]), &["abc123"]);
    assert_eq!(status(&hub, 7).await, "broken");
}

#[tokio::test]
async fn a_coder_that_saw_the_base_before_it_was_repaired_asks_nobody() {
    for checks in [json!([]), json!([job(6, "lint", "success", 1)])] {
        let hub = broken().await;
        moves(&hub, "tip2", checks, &["abc123"]);
        let answer = fix(&hub, 7, "staging is red").await;
        assert_eq!(answer["status"], "outdated", "{answer}");
        assert!(hub.api.calls(OPEN).await.is_empty());
        assert_eq!(hub.github.base_notes().open().await.unwrap(), (vec![], vec![]));
    }
}

/// `github.reconcile` notices a merge up to ten minutes later.
#[tokio::test]
async fn a_repair_that_was_merged_unnoticed_is_not_opened_again() {
    let hub = broken().await;
    fix(&hub, 7, "").await;
    let merged = repair(json!({"state": "closed", "merged": true}));
    // It is merged after the first look at it, and what is known is older.
    let nine = format!("GET {REPO}/pulls/9");
    hub.api.on(&nine, 200, repair(json!({}))).then(&nine, 200, merged);
    let answer = fix(&hub, 8, "").await;
    assert_eq!(answer["status"], "outdated", "{answer}");
    assert!(answer["reason"].as_str().unwrap().contains("#9"), "{answer}");
    moves(&hub, "tip2", json!([]), &["def456"]);
    assert_eq!(fix(&hub, 8, "").await["status"], "outdated");
    assert_eq!(hub.api.calls(OPEN).await.len(), 1);
    // The one that waited for it is not forgotten when the next one is opened.
    moves(&hub, "tip2", json!([job(6, "lint", "failure", 0)]), &[]);
    hub.api.on(&format!("GET {REPO}/git/commits/tip2"), 200, json!({"tree": {"sha": "t"}}));
    hub.api.on(OPEN, 201, repair(json!({"number": 10})));
    assert_eq!(fix(&hub, 8, "").await["number"], 10);
    hub.api.on(&format!("GET {REPO}/pulls/10"), 200, repair(json!({"number": 10})));
    assert_eq!(reconcile(&hub).await["base_waits_released"], 1);
    assert_eq!(started(&hub), [10, 7]);
}

#[tokio::test]
async fn a_skipped_job_or_another_of_the_same_name_does_not_pass_a_check() {
    let lint = |id, conclusion| job(id, "lint", conclusion, 1);
    for (on_base, expected) in [
        (json!([lint(5, "skipped")]), "unknown"),
        (json!([lint(5, "neutral")]), "healthy"),
        (json!([lint(5, "success"), lint(6, "failure")]), "unknown"),
        (json!([lint(5, "failure"), lint(6, "success")]), "unknown"),
        (json!([lint(5, "success"), lint(6, "success")]), "healthy"),
        (json!([lint(5, "failure"), lint(6, "failure"), lint(4, "skipped")]), "broken"),
    ] {
        let hub = stale().await;
        hub.checks("tip", on_base.clone());
        assert_eq!(status(&hub, 7).await, expected, "{on_base}");
        assert!(hub.writes().await.is_empty(), "{on_base}");
    }
    // Nor does it make a repair needless.
    let hub = broken().await;
    fix(&hub, 7, "").await;
    opened(&hub, repair(json!({})), &["carrier-waiting"]);
    let now = |id, conclusion| job(id, "lint", conclusion, -1);
    for checks in [json!([now(6, "skipped")]), json!([now(6, "failure"), now(5, "success")])] {
        hub.checks("tip", checks.clone());
        assert_eq!(reconcile(&hub).await["base_waits_released"], 0, "{checks}");
        assert!(hub.api.calls(CLOSE).await.is_empty(), "{checks}");
    }
}

/// Nobody pays a coder for what is being repaired.
#[tokio::test]
async fn while_a_repair_is_open_its_checks_are_broken() {
    let hub = broken().await;
    fix(&hub, 7, "").await;
    opened(&hub, repair(json!({})), &[]);
    // Without checks, with the old result that misled everybody, and moved on.
    hub.checks("tip", json!([]));
    assert_eq!(status(&hub, 8).await, "broken");
    hub.checks("tip", json!([job(5, "lint", "success", 60)]));
    assert_eq!(status(&hub, 8).await, "broken");
    assert_eq!(fix(&hub, 8, "").await["status"], "waiting");
    moves(&hub, "tip2", json!([]), &["def456"]);
    assert_eq!(status(&hub, 8).await, "broken");
    // It is about nothing else.
    hub.checks("def456", json!([job(9, "lint", "failure", 1), job(10, "test", "failure", 1)]));
    assert_eq!(status(&hub, 8).await, "outdated");
    // The base branch works again.
    hub.checks("def456", json!([job(9, "lint", "failure", 1)]));
    hub.compared("tip2", "def456", 0);
    hub.checks("tip2", json!([job(6, "lint", "success", -1)]));
    assert_eq!(status(&hub, 8).await, "healthy");
}

#[tokio::test]
async fn a_workflow_that_may_deploy_is_not_run_again() {
    let hub = stale().await;
    let jobs =
        json!({"jobs": [{"name": "lint", "conclusion": "success"}, {"name": "deploy", "conclusion": "success"}]});
    hub.api.on(&format!("GET {REPO}/actions/runs/50/jobs"), 200, jobs);
    let answer = result(look(&hub, 7).await);
    assert_eq!(answer["status"], "unknown");
    assert!(answer["reason"].as_str().unwrap().contains("runs deploy on staging"), "{answer}");
    // It is there in the pull request, but does nothing.
    hub.checks("abc123", json!([job(7, "lint", "failure", 1), job(8, "deploy", "skipped", 1)]));
    assert_eq!(status(&hub, 7).await, "unknown");
    assert!(hub.writes().await.is_empty());
}

#[tokio::test]
async fn nothing_that_may_deploy_runs_again() {
    let deploy = "name: Deploy\non: {workflow_run: {workflows: [CI], types: [completed]}}\njobs: {}\n";
    let push = CI.replace("- run: make lint", "- {if: \"github.event_name == 'push'\", run: make release}");
    let file = |path, text| (path, "100644", text);
    for (default, tip, why) in [
        (vec![file(CI_PATH, CI), file(".github/workflows/deploy.yml", deploy)], CI, "deploy.yml may start whenever CI"),
        (vec![file(CI_PATH, CI)], push.as_str(), "does not do the same for every event"),
    ] {
        let hub = stale().await;
        hub.files("main", &default);
        hub.files("tip", &[file(CI_PATH, tip)]);
        let answer = look_result(&hub, 7).await;
        assert_eq!(answer["status"], "unknown");
        assert!(answer["reason"].as_str().unwrap().contains(why), "{answer}");
        assert!(hub.writes().await.is_empty());
    }
    // What it is cannot be told.
    let hub = stale().await;
    hub.api.on(&format!("GET {REPO}/actions/runs/50"), 404, json!({"message": "Not Found"}));
    assert_eq!(status(&hub, 7).await, "unknown");
    assert!(hub.writes().await.is_empty());
}

/// The base branch has other workflow files than the default branch.
#[tokio::test]
async fn the_fallback_app_creates_the_branch_the_main_one_may_not() {
    use crate::github::fixture::SECOND;
    let refs = format!("POST {REPO}/git/refs");
    let refusal = json!({"message": "refusing to allow a GitHub App to create or update workflow"});
    for (default, fallback, expected) in
        [("name: CI\n", true, "waiting"), (CI, true, "person"), ("name: CI\n", false, "person")]
    {
        let hub = broken_on(Hub::with_second_app().await).await;
        hub.files("main", &[(CI_PATH, "100644", default)]);
        hub.api.on(&refs, 403, refusal.clone()).then(&refs, 201, json!({}));
        let mut config = json!({"operation": "fix_base"});
        if fallback {
            config["fallback_app"] = json!(SECOND);
        }
        let answer = result(step(&hub, 7, config).await);
        assert_eq!(answer["status"], expected, "{answer}");
        let writers = hub.writers().await;
        assert_eq!(writers.iter().any(|token| token == "ghs_inst43"), expected == "waiting", "{writers:?}");
        if expected == "waiting" {
            // Its commit and its branch; the pull request is the main App's.
            assert_eq!(writers[2..], ["ghs_inst43", "ghs_inst43", "ghs_inst42"]);
        }
    }
}

/// Carrier stops while it opens the repair.
#[tokio::test]
async fn a_crash_does_not_keep_the_base_branch_from_its_repair() {
    let hub = broken().await;
    let config = json!({"operation": "fix_base"});
    let reached = std::sync::Arc::new(tokio::sync::Notify::new());
    let signal = reached.clone();
    hub.api.serve(move |request| {
        let is_it = request.method.as_str() == "POST" && request.url.path().ends_with("/git/refs");
        is_it.then(|| signal.notify_one());
        is_it.then(|| (502, json!({"message": "too late"})))
    });
    tokio::select! {
        biased;
        () = reached.notified() => {}
        _ = step(&hub, 7, config) => panic!("it was not stopped"),
    }
    hub.api.serve(|_| None);
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(121)).await;
    tokio::time::resume();
    assert_eq!(fix(&hub, 7, "").await["status"], "waiting");
    // Now there is one, for good.
    hub.api.on(&format!("GET {REPO}/pulls/9"), 200, repair(json!({"state": "closed"})));
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(24 * 3600)).await;
    tokio::time::resume();
    let again = fix(&hub, 7, "").await;
    assert!(again["reason"].as_str().unwrap().contains("at this commit"), "{again}");
}

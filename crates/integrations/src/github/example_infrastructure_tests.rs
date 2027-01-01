//! A runner that fails the checks before a step of the project runs, as in
//! pull request 30 of SupplyCommander: `packs/github/fix-pull-requests.yaml`.

use chrono::{Duration, Utc};

use super::broken_base::all_workflows;
use super::*;

const RETRY: &str = "POST /repos/acme/api/actions/runs/70/rerun-failed-jobs";

fn ended(id: u64, conclusion: &str) -> Value {
    // Long enough for every pause.
    let at = (Utc::now() - Duration::hours(2)).to_rfc3339();
    json!([with(check("test", conclusion), json!({"id": id, "completed_at": at}))])
}

/// The checkout of `test` failed on `sha`; the base branch passes it.
pub(super) fn runner_fails(hub: &Hub, sha: &str, id: u64) {
    let steps = json!([{"name": "Run actions/checkout@v4", "conclusion": "failure"}]);
    let job = json!({"run_id": 70, "conclusion": "failure", "steps": steps});
    hub.api.on(&format!("GET {REPO}/actions/jobs/{id}"), 200, job).on(RETRY, 201, json!({})).on(
        &format!("GET {REPO}/pulls/7/files"),
        200,
        json!([{"filename": "mcp/uv.lock"}]),
    );
    hub.checks(sha, ended(id, "failure"));
}

/// Running them again helps.
pub(super) fn runner_is_repaired(hub: &Hub, sha: &str) {
    let checks = json!({"check_runs": ended(11, "success")});
    hub.api.when(RETRY, &format!("GET {REPO}/commits/{sha}/check-runs"), 200, checks);
}

impl World {
    fn runner_fails(&self, sha: &str, id: u64) {
        runner_fails(&self.hub, sha, id);
    }

    fn runner_is_repaired(&self, sha: &str) {
        runner_is_repaired(&self.hub, sha);
    }

    pub(super) async fn retries(&self) -> usize {
        self.hub.api.calls(RETRY).await.len()
    }
}

#[tokio::test]
async fn a_failed_checkout_runs_again_and_neither_coder_nor_person_hears_of_it() {
    for workflow in all_workflows() {
        let world = World { workflow, ..World::new(red()).await };
        world.runner_fails("abc123", 7);
        world.runner_is_repaired("abc123");
        world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
        world.run().await;
        assert_eq!(world.labels().await, ["carrier-approved"], "{:?}", world.comments().await);
        assert_eq!(world.retries().await, 1);
    }
}

/// The checks of the coder's own commit: it can only say that it needs help.
#[tokio::test]
async fn a_failed_checkout_an_agent_reports_runs_again_too() {
    for workflow in all_workflows() {
        for blocked in [None, Some("the runner has no git-lfs")] {
            let world = World { workflow, ..World::new(red()).await };
            world.runner_fails("fixed", 8);
            world.runner_is_repaired("fixed");
            let failed = json!({"check_runs": ended(8, "failure")});
            world.hub.api.on(&format!("GET {REPO}/commits/fixed/check-runs"), 200, failed);
            world.visit("repair", move |hub| {
                hub.head("fixed", json!(true));
                hub.compared("tip", "fixed", 0);
                hub.status("fixed", json!({"state": "pending", "total_count": 0, "statuses": []}));
                let mut result = answer(false, json!({"coder": coder(Some("fixed"))}))?;
                result["work"]["blocked_by_repository"] = json!(blocked);
                Ok(result)
            });
            world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
            world.run().await;
            assert_eq!(world.labels().await, ["carrier-approved"], "{:?}", world.comments().await);
            assert_eq!(world.retries().await, 1);
        }
    }
}

#[tokio::test]
async fn a_runner_that_stays_broken_is_named_to_a_person() {
    for workflow in all_workflows() {
        let world = World { workflow, ..World::new(red()).await };
        world.runner_fails("abc123", 7);
        world.hub.api.on(RETRY, 403, json!({"message": "Unable to retry this workflow run"}));
        world.run().await;
        world.asked("Run actions/checkout@v4").await;
        assert!(world.comments().await[0].contains("problem of the runner"), "{:?}", world.comments().await);
    }
}

#[tokio::test]
async fn a_failed_test_goes_to_the_coder_and_does_not_run_again() {
    let world = World::new(red()).await;
    world.runner_fails("abc123", 7);
    let steps = json!([{"name": "Run actions/checkout@v4", "conclusion": "success"},
                       {"name": "Test", "conclusion": "failure"}]);
    let job = json!({"run_id": 70, "conclusion": "failure", "steps": steps});
    world.hub.api.on(&format!("GET {REPO}/actions/jobs/7"), 200, job);
    world.visit("repair", |hub| {
        pushed(hub, "fixed");
        answer(true, json!({"coder": coder(Some("fixed")), "qa": qa("pass")}))
    });
    world.run().await;
    assert_eq!((world.labels().await, world.retries().await), (vec!["carrier-approved".to_owned()], 0));
}

//! `packs/github/update-forks.yaml` and what `fix-pull-requests.yaml` makes of
//! the pull requests it opens: acme/api is a fork of upstream/api.

use super::*;
use crate::github::fixture::{fork_update, SYNC_PATH};
use crate::testing::{build, context};
use carrier_core::model::StepStatus;

const UPDATE: &str = include_str!("../../packs/github/update-forks.yaml");
const CHECK: &str = include_str!("../../packs/github/check-fork-update.yaml");
const TARGET: &str = "PATCH /repos/acme/api/git/refs/heads/staging";
/// The branch of the update moves.
const MERGED: &str = "PATCH /repos/acme/api/git/refs/heads/carrier/upstream%2Dsync%2Dabc123";
const OPEN: &str = "POST /repos/acme/api/pulls";

impl World {
    /// Upstream has something new, and nothing is in conflict unless
    /// `mergeable` says so.
    async fn forked(mergeable: bool) -> Self {
        let world = Self { workflow: EXAMPLE, ..Self::new(green()).await };
        world.hub.fork();
        world.shows("abc123", mergeable);
        world.hub.api.on(&format!("GET {REPO}/pulls"), 200, json!([]));
        world.hub.checks("abc123", green());
        world
    }

    /// The pull request is at `sha`.
    fn shows(&self, sha: &str, mergeable: bool) {
        shows(&self.hub, sha, mergeable, "staging");
    }

    /// One night: the shipped step, and what it starts.
    async fn night(&self) -> Option<Run> {
        let workflow: Value = serde_norway::from_str(UPDATE).unwrap();
        let mut step = workflow["steps"][1].clone();
        step["fallback_app"] = json!(SECOND);
        let kind =
            GitHubStep::new(self.hub.github.clone(), self.hub.effects.clone()).starting_runs(self.hub.router.clone());
        let before = self.hub.started().len();
        let looked = build(&kind, step, json!([])).unwrap().run(context(json!({}))).await;
        assert!(looked.is_ok(), "{looked:?}");
        let request = self.hub.starter.requests().get(before)?.clone();
        let expected = if self.workflow == CHECK { "github-check-fork-update" } else { "github-fix-pull-requests" };
        assert_eq!(request.workflow_id, expected);
        let run = self.run_for(request.state["trigger_payload"].clone()).await;
        self.hub.starter.runs.0.lock().unwrap().last_mut().unwrap().status = run.status;
        Some(run)
    }

    async fn moved(&self) -> Vec<Value> {
        self.hub.api.bodies(TARGET).await
    }
}

fn shows(hub: &Hub, sha: &str, mergeable: bool, base: &str) {
    let mut pr = fork_update();
    pr["head"]["sha"] = json!(sha);
    let base = json!({"ref": base, "repo": {"full_name": "acme/api"}});
    hub.update(with(pr, json!({"mergeable": mergeable, "base": base})));
    hub.api.on(&format!("GET {REPO}/git/ref/heads/{SYNC_PATH}"), 200, json!({"object": {"sha": sha}}));
}

/// Both sides are on the branch now, at `sha`, and its checks are green.
fn merged(hub: &Hub, sha: &str, tip: &str) {
    shows(hub, sha, true, "staging");
    hub.compared(tip, sha, 0);
    hub.checks(sha, green());
}

/// The fork's branch goes into the update.
fn merges_cleanly(hub: &Hub) {
    let mut pr = fork_update();
    pr["head"]["sha"] = json!("both");
    hub.files("abc123", &[("a", FILE, "1\n")]);
    hub.merged_files(&[("a", FILE, "3\n")]);
    hub.api.on(&format!("POST {REPO}/git/commits"), 201, json!({"sha": "both"}));
    hub.api.when(MERGED, &format!("GET {REPO}/pulls/7"), 200, pr);
    hub.compared("tip", "both", 0);
    hub.checks("both", green());
    hub.commit("both", "Merge");
}

#[tokio::test]
async fn a_night_without_news_starts_no_agent() {
    let world = World::forked(true).await;
    world.hub.compared("abc123", "tip", 0);
    assert!(world.night().await.is_none());
    assert!(world.hub.writes().await.is_empty());
}

#[tokio::test]
async fn a_clean_merge_needs_only_a_reviewer() {
    let world = World::forked(true).await;
    merges_cleanly(&world.hub);
    world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    let run = world.night().await.unwrap();
    assert_eq!(run.status, RunStatus::Completed);
    let brief = run.state["github_event"]["brief"].as_str().unwrap();
    assert!(brief.contains("the fork acme/api up to date with\nupstream/api, `main` at abc123"), "{brief}");
    assert!(!brief.contains('{'), "{brief}");
    // Exactly the validated commit, without force.
    assert_eq!(world.moved().await, [json!({"sha": "both", "force": false})]);
    assert!(world.labels().await.is_empty() && world.comments().await.is_empty());
}

#[tokio::test]
async fn a_conflict_goes_to_a_coder_and_a_lost_side_back_to_it() {
    let world = World::forked(false).await;
    world.visit("repair", |hub| {
        merged(hub, "both", "tip");
        answer(true, json!({"coder": coder(Some("both")), "qa": qa("pass")}))
    });
    world.night().await.unwrap();
    assert_eq!(world.moved().await, [json!({"sha": "both", "force": false})]);

    // The merge is clean, but the reviewer misses the fork's feature.
    let world = World::forked(true).await;
    merges_cleanly(&world.hub);
    world.visit("validate", |_| answer(false, json!({"qa": qa("fail")})));
    world.visit("repair", |hub| {
        assert!(hub.started().len() == 1);
        merged(hub, "restored", "tip");
        answer(true, json!({"coder": coder(Some("restored")), "qa": qa("pass")}))
    });
    world.night().await.unwrap();
    assert_eq!(world.moved().await, [json!({"sha": "restored", "force": false})]);
}

#[tokio::test]
async fn what_cannot_be_solved_stays_one_pull_request() {
    let world = World::forked(false).await;
    world.visit("repair", |_| answer(false, json!({"coder": coder(None)})));
    world.night().await.unwrap();
    world.asked("carrier needs a person").await;
    assert!(world.moved().await.is_empty());

    // The next nights: no other pull request, comment or agent.
    let labels = json!([{"name": "carrier-needs-human"}]);
    world.hub.update(with(fork_update(), json!({"mergeable": false, "labels": labels})));
    assert!(world.night().await.is_none() && world.night().await.is_none());
    assert_eq!((world.comments().await.len(), world.hub.api.bodies(OPEN).await.len()), (1, 1));
}

#[tokio::test]
async fn a_target_that_moves_meanwhile_is_merged_again_first() {
    let world = World::forked(false).await;
    world.visit("repair", |hub| {
        merged(hub, "both", "tip");
        // GitHub refuses the move, because somebody pushed to the fork.
        hub.api.on(TARGET, 422, json!({"message": "Update is not a fast forward"})).then(TARGET, 200, json!({}));
        hub.api.when(TARGET, &format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": "newer"}}));
        hub.compared_since("tip", "newer", "both", 1);
        let mut pr = fork_update();
        pr["head"]["sha"] = json!("all");
        hub.files("both", &[("a", FILE, "3\n")]);
        hub.files("newer", &[("a", FILE, "4\n")]);
        hub.merged_files(&[("a", FILE, "4\n")]);
        hub.api.on(&format!("POST {REPO}/git/commits"), 201, json!({"sha": "all"}));
        hub.api.when(MERGED, &format!("GET {REPO}/pulls/7"), 200, pr);
        hub.compared("newer", "all", 0);
        hub.checks("all", green());
        hub.commit("all", "Merge");
        answer(true, json!({"coder": coder(Some("both")), "qa": qa("pass")}))
    });
    world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    world.night().await.unwrap();
    let moves: Vec<Value> = world.moved().await.into_iter().map(|body| body["sha"].clone()).collect();
    assert_eq!(moves, ["both", "all"]);
}

#[tokio::test]
async fn main_gets_an_approved_pull_request_and_no_push() {
    let world = World::forked(true).await;
    let view = json!({"fork": true, "default_branch": "main",
        "parent": {"full_name": "upstream/api", "default_branch": "main"}});
    let open = with(fork_update(), json!({"base": {"ref": "main", "repo": {"full_name": "acme/api"}}}));
    world
        .hub
        .api
        .on(&format!("GET {REPO}"), 200, view)
        .on(&format!("GET {REPO}/git/ref/heads/main"), 200, json!({"object": {"sha": "tip"}}))
        .on(OPEN, 201, open.clone());
    merges_cleanly(&world.hub);
    let mut pr = open;
    world.hub.update(pr.clone());
    world.hub.api.on(&format!("GET {REPO}/pulls"), 200, json!([]));
    pr["head"]["sha"] = json!("both");
    world.hub.api.when(MERGED, &format!("GET {REPO}/pulls/7"), 200, pr);
    world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    world.night().await.unwrap();
    assert_eq!(world.labels().await, ["carrier-approved"]);
    let writes = world.hub.writes().await;
    assert!(
        !writes.iter().any(|call| call == TARGET || call.contains("/heads/main") || call.contains("/merge")),
        "{writes:?}"
    );
}

/// Many checks need secrets a fork does not have.
#[tokio::test]
async fn checks_that_fail_on_the_fork_too_do_not_stop_its_update() {
    let world = World::forked(true).await;
    merges_cleanly(&world.hub);
    let broken = json!([check("deploy", "failure"), check("test", "success")]);
    world.hub.checks("tip", broken.clone());
    world.hub.checks("both", broken);
    world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    world.night().await.unwrap();
    assert_eq!(world.moved().await.len(), 1);
}

/// The checks of the fork passed long ago and would fail now. GitHub is asked,
/// but nothing is repaired: that may come from upstream, or needs a person.
#[tokio::test]
async fn a_fork_that_broke_without_a_commit_gets_its_update_and_no_repair() {
    let lint = |id: u64, conclusion: &str, hours: i64| {
        let at = (chrono::Utc::now() - chrono::Duration::hours(hours)).to_rfc3339();
        with(check("lint", conclusion), json!({"id": id, "completed_at": at}))
    };
    let world = World::forked(true).await;
    merges_cleanly(&world.hub);
    world.hub.checks("tip", json!([lint(5, "success", 72)]));
    world.hub.checks("both", json!([lint(8, "failure", 0)]));
    let rerun = format!("POST {REPO}/actions/runs/50/rerun");
    let red = json!({"check_runs": [lint(6, "failure", 0)]});
    // What the run did; the merge above is about other files.
    let path = ".github/workflows/ci.yml";
    world
        .hub
        .files("ci", &[(path, FILE, "name: CI\non: [push, pull_request]\njobs: {lint: {steps: [{run: lint}]}}\n")]);
    let fifty = format!("GET {REPO}/actions/runs/50");
    world
        .hub
        .api
        .on(&format!("GET {REPO}/actions/jobs/5"), 200, json!({"run_id": 50}))
        .on(
            &format!("GET {REPO}/actions/runs/50/jobs"),
            200,
            json!({"jobs": [{"name": "lint", "conclusion": "success"}]}),
        )
        .on(&format!("GET {REPO}/git/ref/heads/main"), 200, json!({"object": {"sha": "ci"}}))
        .on(&fifty, 200, json!({"path": path, "name": "CI"}))
        .when(&fifty, &format!("GET {REPO}/git/commits/tip"), 200, json!({"tree": {"sha": "citree"}}))
        .on(&rerun, 201, json!({}))
        .when(&rerun, &format!("GET {REPO}/commits/tip/check-runs"), 200, red);
    world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    let run = world.night().await.unwrap();
    assert_eq!(run.status, RunStatus::Completed);
    world.assert_visited();
    assert_eq!(world.hub.api.calls(&rerun).await.len(), 1);
    assert_eq!(world.moved().await, [json!({"sha": "both", "force": false})]);
    // The one pull request is the update itself.
    assert_eq!(world.hub.api.calls(OPEN).await.len(), 1);
    assert!(world.labels().await.is_empty() && world.comments().await.is_empty());
}

#[tokio::test]
async fn an_agent_that_blames_the_fork_leads_to_a_person_and_no_repair() {
    let world = World::forked(false).await;
    world.visit("repair", |_| {
        let mut result = answer(false, json!({"coder": coder(None)}))?;
        result["work"]["blocked_by_repository"] = json!("clippy 1.101 refuses a.rs:3");
        Ok(result)
    });
    world.night().await.unwrap();
    assert_eq!(world.labels().await, ["carrier-needs-human"]);
    assert_eq!((world.hub.api.calls(OPEN).await.len(), world.moved().await.len()), (1, 0));
}

/// In a fork a repair is what it is everywhere: approved and left to a person,
/// while `update-forks` goes on with its own pull request.
#[tokio::test]
async fn a_repair_of_the_forks_own_branch_is_no_update() {
    let world = World::forked(true).await;
    let mut repair = fork_update();
    repair["head"]["ref"] = json!("carrier/fix-base-tip-1");
    repair["title"] = json!("Fix the failing checks of staging");
    world.hub.update(repair.clone());
    world.hub.compared("tip", "abc123", 0);
    world.hub.checks("abc123", green());
    world.hub.api.on(&format!("GET {REPO}/branches/carrier/fix%2Dbase%2Dtip%2D1"), 200, json!({"protected": false}));
    world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    let payload = json!({"repo": "acme/api", "pr_number": 7, "installation_id": "42", "base_branch": "staging",
        "pr_author": "carrier-test[bot]", "base_fix": {"start": "empty", "brief": "Repair staging."}});
    let run = world.run_for(payload).await;
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(world.labels().await, ["carrier-approved"]);
    assert!(world.moved().await.is_empty() && world.hub.api.calls(OPEN).await.is_empty());

    let world = World::forked(true).await;
    repair["number"] = json!(9);
    world.hub.api.on(&format!("GET {REPO}/pulls"), 200, json!([repair]));
    merges_cleanly(&world.hub);
    world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    world.night().await.unwrap();
    assert_eq!((world.hub.api.calls(OPEN).await.len(), world.moved().await.len()), (1, 1));
}

/// `update-forks` goes on only when the step `passed` was reached.
#[tokio::test]
async fn only_a_reviewers_pass_lets_workflow_files_in() {
    let use_of = |version: &str| format!("jobs:\n  a:\n    steps:\n      - uses: actions/checkout@{version}\n");
    let (old, new) = (use_of("v4"), use_of("v5"));
    let answered = |approved: bool, verdict: &str, status: &str| {
        let jobs = json!({"guard": with(qa(verdict), json!({"status": status}))});
        Ok(object(json!({"guard": {"jobs": jobs}, "guard_approved": approved})))
    };
    for (answer, passed) in [
        (answered(true, "pass", "finished"), true),
        (answered(true, "fail", "finished"), false),
        (answered(false, "pass", "finished"), false),
        (answered(true, "pass", "cancelled"), false),
    ] {
        let world = World { workflow: CHECK, ..World::forked(true).await };
        let ci = |content| [("a", FILE, "1"), (".github/workflows/ci.yml", FILE, content)];
        world.hub.files("last", &ci(&old));
        world.hub.files("tip", &[("a", FILE, "2"), (".github/workflows/ci.yml", FILE, &old)]);
        world.hub.files("abc123", &ci(&new));
        world.visit("guard", move |_| answer);
        let run = world.night().await.unwrap();
        assert_eq!(run.status, RunStatus::Completed);
        assert_eq!(run.step_statuses.get("passed") == Some(&StepStatus::Finished), passed, "{:?}", run.step_statuses);
        let request = world.hub.starter.requests()[0].user_request.clone();
        assert!(request.contains("acme/api"), "{request}");
        assert!(world.hub.writes().await.is_empty());
    }
}

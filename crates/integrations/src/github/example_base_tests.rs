//! A base branch that broke without a commit, and the pull requests that were
//! blocked by it: `packs/github/fix-pull-requests.yaml` behind the shipped rule.

use carrier_core::ports::RunFilter;
use chrono::{Duration, Utc};

use super::*;
use crate::github::router::RouterConfig;
use crate::github::ReconcileJob;

const OPEN: &str = "POST /repos/acme/api/pulls";
const RERUN: &str = "POST /repos/acme/api/actions/runs/50/rerun";

fn lint(id: u64, conclusion: &str, hours_ago: i64) -> Value {
    let at = (Utc::now() - Duration::hours(hours_ago)).to_rfc3339();
    with(check("lint", conclusion), json!({"id": id, "completed_at": at}))
}

/// Pull request `number` on a branch of its own.
fn pr(number: u64, branch: &str, sha: &str, author: &str) -> Value {
    let head = json!({"ref": branch, "sha": sha, "repo": {"full_name": "acme/api"}});
    let url = format!("https://github.com/acme/api/pull/{number}");
    with(pull(), json!({"number": number, "head": head, "html_url": url, "labels": [], "user": {"login": author}}))
}

fn update(number: u64, sha: &str) -> Value {
    pr(number, &format!("dependabot/{number}"), sha, "dependabot[bot]")
}

fn repair(sha: &str) -> Value {
    pr(9, "carrier/repair", sha, "carrier-test[bot]")
}

/// Everything GitHub knows about pull requests 7 and 8, and 9, which carrier
/// opens. `staging` passed `lint` days ago; it would fail now.
async fn world() -> World {
    let world = World::new(json!([lint(7, "failure", 0)])).await;
    let hub = &world.hub;
    hub.pulls(&[update(7, "abc123"), update(8, "def456")]);
    hub.checks("def456", json!([lint(8, "failure", 0)]));
    hub.checks("tip", json!([lint(5, "success", 72)]));
    hub.compared("tip", "def456", 0);
    // The commit without changes.
    hub.compared("tip", "merged", 0);
    hub.checks("merged", json!([]));
    let jobs = json!({"jobs": [{"name": "lint", "conclusion": "success"}]});
    hub.api
        .on(&format!("GET {REPO}/actions/jobs/5"), 200, json!({"run_id": 50}))
        .on(&format!("GET {REPO}/actions/runs/50/jobs"), 200, jobs)
        .on(RERUN, 201, json!({}))
        .when(RERUN, &format!("GET {REPO}/commits/tip/check-runs"), 200, json!({"check_runs": [lint(6, "failure", 0)]}))
        .on(&format!("POST {REPO}/git/refs"), 201, json!({}));
    let mut nine = repair("merged");
    nine["head"]["ref"] = json!("carrier/fix-base-tip");
    let listed = json!([update(7, "abc123"), update(8, "def456"), nine]);
    hub.api.on(OPEN, 201, nine.clone()).when(OPEN, &format!("GET {REPO}/pulls"), 200, listed).on(
        &format!("GET {REPO}/pulls/9"),
        200,
        nine,
    );
    for (number, branch) in [(7, "dependabot/7"), (8, "dependabot/8"), (9, "carrier/fix%2Dbase%2Dtip")] {
        hub.api
            .on(&format!("GET {REPO}/branches/{branch}"), 200, json!({"protected": false}))
            .on(&format!("POST {REPO}/issues/{number}/labels"), 200, json!([]))
            .on(&format!("POST {REPO}/issues/{number}/comments"), 201, json!({"id": 1}));
    }
    world
}

impl World {
    async fn labels_of(&self, number: u64) -> Vec<String> {
        let added = self.hub.api.bodies(&format!("POST {REPO}/issues/{number}/labels")).await;
        added.iter().map(|body| body["labels"][0].as_str().unwrap().to_owned()).collect()
    }
}

struct Flow {
    world: World,
    store: Store,
    runs: Arc<RunService>,
    router: Arc<Router>,
}

impl Flow {
    async fn new() -> Self {
        let world = world().await;
        let (store, runs, workflow_id) = world.service().await;
        let setups: Value = serde_norway::from_str(include_str!("../../packs/github/setups.yaml")).unwrap();
        let rules: Vec<Value> = [&setups[1], &setups[2]]
            .iter()
            .map(|setup| with(setup["rules"][0].clone(), json!({"repos": ["acme/api"], "workflow_id": workflow_id})))
            .collect();
        world.hub.policy(json!({ "rules": rules })).await;
        let router = Router::new(world.hub.github.clone(), store.runs(), runs.clone(), RouterConfig::default());
        Self { world, store, runs, router: Arc::new(router) }
    }

    /// The last check of a pull request finished.
    async fn checked(&self, number: u64, sha: &str) {
        let pulls = json!([{"number": number, "base": {"ref": "staging"}, "head": {"ref": "b"}}]);
        let payload = json!({
            "action": "completed", "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
            "check_run": {"name": "lint", "head_sha": sha, "status": "completed", "conclusion": "failure",
                          "pull_requests": pulls},
        });
        match self.router.receive("check_run", None, &payload).await.unwrap() {
            Decision::Route { installation, events } => self.router.route(installation, events).await.unwrap(),
            Decision::Answer(answer) => panic!("not routed: {answer:?}"),
        };
        self.runs.idle().await;
    }

    async fn reconcile(&self) -> (Value, Value) {
        let done = ReconcileJob::new(self.router.clone()).run(object(json!({"min_age_minutes": 0}))).await.unwrap();
        self.runs.idle().await;
        assert_eq!(done["errors"], 0);
        (done["base_repairs_started"].clone(), done["base_waits_released"].clone())
    }

    async fn ended(&self) -> Vec<RunStatus> {
        let (runs, _) = self.store.runs().list(&RunFilter { limit: 50, ..RunFilter::default() }).await.unwrap();
        runs.iter().map(|run| run.status).collect()
    }
}

/// What really happened: a new version of a linter fails every pull request.
#[tokio::test]
async fn one_repair_unblocks_two_updates_and_no_person_is_asked() {
    let flow = Flow::new().await;
    let hub = &flow.world.hub;
    // No agent works on either of them: nothing is scripted.
    flow.checked(7, "abc123").await;
    flow.checked(8, "def456").await;
    for number in [7, 8] {
        assert_eq!(flow.world.labels_of(number).await, ["carrier-fixing", "carrier-waiting"]);
        let told = &hub.api.bodies(&format!("POST {REPO}/issues/{number}/comments")).await[0]["body"];
        assert!(told.as_str().unwrap().contains("https://github.com/acme/api/pull/9"), "{told}");
    }
    assert_eq!((hub.api.calls(RERUN).await.len(), hub.api.calls(OPEN).await.len()), (1, 1));

    // The repair goes to a coder at once, without a look at its empty commit.
    flow.world.visit("repair", |hub| {
        let mut nine = repair("fixed");
        nine["head"]["ref"] = json!("carrier/fix-base-tip");
        hub.pulls(&[update(7, "abc123"), update(8, "def456"), nine]);
        hub.compared("tip", "fixed", 0);
        hub.checks("fixed", json!([lint(9, "success", 0)]));
        answer(true, json!({"coder": coder(Some("fixed")), "qa": qa("pass")}))
    });
    assert_eq!(flow.reconcile().await, (json!(1), json!(0)));
    assert_eq!(flow.world.labels_of(9).await, ["carrier-fixing", "carrier-approved"]);
    assert_eq!(flow.reconcile().await, (json!(0), json!(0)));

    // It is merged. The merge starts no checks on `staging`.
    let merged = with(repair("fixed"), json!({"state": "closed", "merged": true}));
    hub.api.on(&format!("GET {REPO}/pulls/9"), 200, merged);
    hub.pulls(&[update(7, "abc123"), update(8, "def456")]);
    hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": "tip2"}}));
    hub.checks("tip2", json!([]));
    for sha in ["abc123", "def456"] {
        hub.compared("tip2", sha, 0);
        hub.checks(sha, json!([lint(10, "success", 0)]));
        flow.world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    }
    assert_eq!(flow.reconcile().await, (json!(0), json!(2)));
    flow.world.assert_visited();
    for number in [7, 8] {
        assert_eq!(flow.world.labels_of(number).await[2..], ["carrier-fixing", "carrier-approved"]);
    }
    assert_eq!(flow.reconcile().await, (json!(0), json!(0)));
    assert_eq!(flow.ended().await, [RunStatus::Completed; 5]);
}

/// Carrier may not run checks again, so a coder finds out.
#[tokio::test]
async fn the_finding_of_a_coder_opens_the_repair_too() {
    let world = world().await;
    world.hub.api.on(RERUN, 403, json!({"message": "Resource not accessible by integration"}));
    world.hub.checks("tip", json!([lint(5, "success", 72)]));
    world.visit("repair", |hub| {
        // The same request must not change the answer a second time.
        hub.checks("tip", json!([lint(5, "success", 72)]));
        let mut result = answer(false, json!({"coder": coder(None)}))?;
        result["work"]["blocked_by_repository"] = json!("clippy 1.101 refuses a.rs:3");
        Ok(result)
    });
    world.run().await;
    assert_eq!(world.labels().await, ["carrier-waiting"], "{:?}", world.comments().await);
    let body = &world.hub.api.bodies(OPEN).await[0]["body"];
    assert!(body.as_str().unwrap().contains("clippy 1.101 refuses a.rs:3"), "{body}");
}

/// Only a weaker check would help: that is for a person, and no other repair.
#[tokio::test]
async fn a_repair_no_commit_can_make_goes_to_a_person() {
    let world = world().await;
    let mut seven = update(7, "abc123");
    seven["head"]["ref"] = json!("carrier/fix-base-tip");
    world.hub.pulls(&[seven]);
    world.visit("repair", |_| {
        let mut result = answer(false, json!({"coder": coder(None)}))?;
        result["work"]["blocked_by_repository"] = json!("only without the lint");
        Ok(result)
    });
    let payload = json!({"repo": "acme/api", "pr_number": 7, "installation_id": "42", "base_branch": "staging",
                         "pr_author": "carrier-test[bot]", "base_fix": {"start": "abc123", "checks": ["lint"]}});
    world.run_for(payload).await;
    world.asked("only without the lint").await;
    assert!(world.hub.api.calls(OPEN).await.is_empty());
}

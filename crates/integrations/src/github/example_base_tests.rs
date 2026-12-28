//! A base branch that broke without a commit, and the pull requests that were
//! blocked by it: `packs/github/fix-pull-requests.yaml` behind the shipped rule.

use carrier_core::ports::RunFilter;
use chrono::{Duration, Utc};

use super::*;
use crate::github::fixture::running;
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
async fn world_of(workflow: &'static str) -> World {
    let world = World { workflow, ..World::new(json!([lint(7, "failure", 0)])).await };
    let hub = &world.hub;
    let path = ".github/workflows/ci.yml";
    let ci = [(path, FILE, "name: CI\non: [push, pull_request]\njobs: {lint: {steps: [{run: make lint}]}}\n")];
    ["tip", "main"].iter().for_each(|commit| hub.files(commit, &ci));
    hub.pulls(&[update(7, "abc123"), update(8, "def456")]);
    hub.checks("def456", json!([lint(8, "failure", 0)]));
    hub.checks("tip", json!([lint(5, "success", 72)]));
    hub.compared("tip", "def456", 0);
    // The commit without changes.
    hub.compared("tip", "merged", 0);
    hub.checks("merged", json!([]));
    let jobs = json!({"jobs": [{"name": "lint", "conclusion": "success"}]});
    hub.api
        .on(&format!("GET {REPO}/git/ref/heads/main"), 200, json!({"object": {"sha": "main"}}))
        .on(&format!("GET {REPO}/actions/jobs/5"), 200, json!({"run_id": 50}))
        .on(&format!("GET {REPO}/actions/runs/50"), 200, json!({"path": path, "name": "CI"}))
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
            .on(&format!("GET {REPO}/issues/{number}/comments"), 200, json!([]))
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

/// Like a real one that was made from the first version.
const OWN: &str = "dependabot-fix";
const EARLIER: [&str; 3] = [
    include_str!("../../packs/github/earlier/fix-pull-requests-1.yaml"),
    include_str!("../../packs/github/earlier/fix-pull-requests-1b.yaml"),
    include_str!("../../packs/github/earlier/fix-pull-requests-2.yaml"),
];

/// The shipped workflow, and those people made from each earlier one.
fn all_workflows() -> impl Iterator<Item = &'static str> {
    std::iter::once(EXAMPLE).chain(EARLIER.into_iter().map(own))
}

/// What docs/github.md says to add to a workflow of somebody's own: steps, and
/// routes of steps that are there.
fn recipe() -> (Vec<Value>, Value) {
    let docs = include_str!("../../../../docs/github.md").replace('\r', "");
    let recipe = docs.split_once("{#broken-base-own-workflow}").unwrap().1;
    let blocks: Vec<&str> = recipe.split("```yaml\n").skip(1).map(|part| part.split_once("```").unwrap().0).collect();
    (serde_norway::from_str(blocks[0]).unwrap(), serde_norway::from_str(blocks[1]).unwrap())
}

/// A workflow somebody made from the `earlier` version of the shipped one, with
/// what docs/github.md says to add.
fn own(earlier: &str) -> &'static str {
    let (added, routes) = recipe();
    let earlier = earlier.replace('\r', "");
    let brief = "      {github_event.brief}\n";
    let mut texts = vec![
        ("labels: [carrier-approved]}", "labels: [carrier-approved, carrier-waiting]}"),
        (
            "also fails on the base branch.",
            "also fails on the base branch, unless the request says that this pull request repairs it.",
        ),
    ];
    if !earlier.contains(brief) {
        texts.push(("      Titles, changelogs", "      {github_event.brief}\n      Titles, changelogs"));
    }
    let text = texts.iter().fold(earlier, |text, (from, to)| {
        assert!(text.contains(from), "{from}");
        text.replacen(from, to, 1)
    });
    let mut workflow: Value = serde_norway::from_str(&text).unwrap();
    workflow["id"] = json!(OWN);
    let steps = workflow["steps"].as_array_mut().unwrap();
    for (id, new) in routes.as_object().unwrap() {
        let step = steps.iter_mut().find(|step| step["id"] == id.as_str()).unwrap();
        let old = step["routes"].as_array_mut().unwrap();
        let is_replaced = |route: &Value| {
            let when = route["when"].as_str().unwrap_or_default();
            !when.contains("upstream")
                && (when.contains("only_base_failures") || when.contains("blocked_by_repository"))
        };
        let at = old.iter().position(is_replaced);
        assert_eq!(at.is_none(), ["synced", "hand_over"].contains(&id.as_str()), "{id}");
        if let Some(at) = at {
            old.remove(at);
        }
        old.splice(at.unwrap_or(0)..at.unwrap_or(0), new.as_array().unwrap().clone());
    }
    let triage = steps.iter().position(|step| step["id"] == "triage").unwrap();
    steps.splice(triage + 1..triage + 1, added);
    Box::leak(serde_norway::to_string(&workflow).unwrap().into_boxed_str())
}

/// The steps are those that are shipped, and with the second version nothing
/// that is shipped is missing.
#[test]
fn the_recipe_agrees_with_the_shipped_workflow() {
    let steps = |text: &str| -> HashMap<String, Value> {
        let workflow: Value = serde_norway::from_str(text).unwrap();
        let steps = workflow["steps"].as_array().unwrap().clone();
        steps
            .into_iter()
            .map(|step| (step["id"].as_str().unwrap().to_owned(), with(step, json!({"text": null}))))
            .collect()
    };
    let shipped = steps(EXAMPLE);
    for step in recipe().0 {
        assert_eq!(with(step.clone(), json!({"text": null})), shipped[step["id"].as_str().unwrap()]);
    }
    let made = steps(own(EARLIER[2]));
    for (id, step) in &shipped {
        // Steps the shipped one has for other reasons are not this recipe's.
        let Some(made) = made.get(id) else { continue };
        for route in step["routes"].as_array().into_iter().flatten() {
            assert!(made["routes"].as_array().unwrap().contains(route), "{id}: {route}");
        }
    }
}

impl Flow {
    async fn new() -> Self {
        Self::of(EXAMPLE).await
    }

    async fn of(workflow: &'static str) -> Self {
        let world = world_of(workflow).await;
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

    async fn all(&self) -> Vec<Run> {
        self.store.runs().list(&RunFilter { limit: 50, ..RunFilter::default() }).await.unwrap().0
    }

    async fn ended(&self) -> Vec<RunStatus> {
        self.all().await.iter().map(|run| run.status).collect()
    }
}

/// What really happened: a new version of a linter fails every pull request.
#[tokio::test]
async fn one_repair_unblocks_two_updates_and_no_person_is_asked() {
    one_repair_unblocks_two_updates(&Flow::new().await).await;
}

/// The same for a workflow of somebody's own with a rule of its own, as in
/// docs/github-setup.md: it repairs the base branch, and it goes on afterwards.
#[tokio::test]
async fn a_workflow_of_somebodys_own_gets_the_repair_and_the_released_updates() {
    let flow = Flow::of(own(EARLIER[1])).await;
    let rule = json!({"name": "dependabot", "events": ["check_run"], "pull_request": true, "repos": ["acme/api"],
        "authors": ["dependabot[bot]"], "exclude_labels": ["carrier-fixing", "carrier-needs-human", "carrier-approved"],
        "wait_for_all_checks": true, "on_conflict": true, "dedupe": "pr_head", "restart_on_conflict": true,
        "restart_ignores_labels": ["carrier-approved"], "action": "workflow", "workflow_id": OWN});
    flow.world.hub.policy(json!({ "rules": [rule] })).await;
    one_repair_unblocks_two_updates(&flow).await;
    assert!(flow.all().await.iter().all(|run| run.graph_id == OWN));
}

async fn one_repair_unblocks_two_updates(flow: &Flow) {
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

/// `staging` was repaired while a run was at work: it is at `tip2`, which GitHub
/// merges into the branch when it is asked to, and then `lint` passes.
fn repaired(hub: &Hub) {
    hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": "tip2"}}));
    // Merged with a workflow's token, which starts no checks.
    hub.checks("tip2", json!([]));
    hub.compared("tip2", "abc123", 1);
    hub.compared("tip2", "synced", 0);
    hub.commit("synced", "Merge staging");
    hub.checks("synced", json!([lint(20, "success", 0)]));
    let merge = format!("PUT {REPO}/pulls/7/update-branch");
    hub.api.when(&merge, &format!("GET {REPO}/pulls/7"), 200, update(7, "synced"));
}

/// It gets what is new there. Neither a coder nor a person has to do anything.
#[tokio::test]
async fn a_repair_that_is_merged_during_a_run_is_brought_in() {
    for workflow in all_workflows() {
        let world = world_of(workflow).await;
        // It was up to date when the run began.
        let before = format!("GET {REPO}/commits/abc123/check-runs");
        world.hub.api.serve({
            let hub = world.hub.clone();
            let mut looked = false;
            move |request| {
                if !looked && format!("{} {}", request.method, request.url.path()) == before {
                    looked = true;
                    repaired(&hub);
                }
                None
            }
        });
        world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
        world.run().await;
        assert_eq!(world.labels().await, ["carrier-approved"], "{:?}", world.comments().await);
        assert!(world.comments().await.is_empty());
    }
}

/// The coder saw the old base branch and says that it is broken.
#[tokio::test]
async fn a_repair_that_is_merged_while_a_coder_works_is_brought_in() {
    for workflow in all_workflows() {
        let world = world_of(workflow).await;
        world.hub.api.on(RERUN, 403, json!({"message": "Resource not accessible by integration"}));
        world.visit("repair", |hub| {
            repaired(hub);
            let mut result = answer(false, json!({"coder": coder(None)}))?;
            result["work"]["blocked_by_repository"] = json!("clippy 1.101 refuses a.rs:3");
            Ok(result)
        });
        world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
        world.run().await;
        assert_eq!(world.labels().await, ["carrier-approved"], "{:?}", world.comments().await);
        assert!(world.hub.api.calls(OPEN).await.is_empty());
    }
}

/// Carrier may not write to the branch: that is a question, asked once.
#[tokio::test]
async fn a_branch_that_cannot_get_the_repair_goes_to_a_person() {
    for workflow in all_workflows() {
        let world = world_of(workflow).await;
        world.hub.checks("tip", json!([lint(5, "success", 1)]));
        world.hub.compared("tip", "abc123", 1);
        world.hub.api.on(&format!("GET {REPO}/branches/dependabot/7"), 200, json!({"protected": true}));
        world.run().await;
        world.asked("protected branch").await;
    }
}

/// The update of a fork goes on, whatever version the workflow was made from
/// that knows forks.
#[tokio::test]
async fn what_fails_on_a_fork_too_does_not_stop_its_update() {
    for workflow in [EXAMPLE, own(EARLIER[2])] {
        let world = world_of(workflow).await;
        let red = |id| lint(id, "failure", 0);
        world.hub.checks("tip", json!([running("lint")]));
        let seven = pr(7, "carrier/upstream-sync-abc123", "abc123", "carrier-test[bot]");
        world.hub.pulls(&[seven]);
        // Not known at first: the base branch still runs it.
        let tip = format!("GET {REPO}/commits/tip/check-runs");
        world.hub.api.then(&tip, 200, json!({"check_runs": [red(6)]}));
        world.hub.api.on(&format!("GET {REPO}/branches/staging"), 200, json!({"protected": true}));
        world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
        let payload = json!({"repo": "acme/api", "pr_number": 7, "installation_id": "42", "base_branch": "staging",
            "pr_author": "carrier-test[bot]", "upstream": "upstream/api"});
        world.run_for(payload).await;
        assert_eq!(world.labels().await, ["carrier-approved"], "{:?}", world.comments().await);
        assert!(world.hub.api.calls(OPEN).await.is_empty());
    }
}

/// Carrier may not run checks again, so a coder finds out.
#[tokio::test]
async fn the_finding_of_a_coder_opens_the_repair_too() {
    for workflow in all_workflows() {
        a_finding_opens_the_repair(world_of(workflow).await).await;
    }
}

async fn a_finding_opens_the_repair(world: World) {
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
    for workflow in all_workflows() {
        nobody_repairs_a_repair(world_of(workflow).await).await;
    }
}

async fn nobody_repairs_a_repair(world: World) {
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

/// The main App may not change workflow files, and need not: the change is
/// checked, reviewed and committed with the other App.
#[tokio::test]
async fn a_repair_of_a_workflow_file_is_committed_with_the_second_app() {
    for workflow in all_workflows() {
        let world = World { workflow, ..World::needing_node_24().await };
        world.proposes("node-version: 22", "node-version: 24");
        world.guard("pass", |_| ());
        world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
        let payload = json!({"repo": "acme/api", "pr_number": 7, "installation_id": "42", "base_branch": "staging",
            "pr_author": "carrier-test[bot]", "base_fix": {"start": "abc123", "checks": ["test"]}, "brief": "Repair it."});
        let run = world.run_for(payload).await;
        assert_eq!(world.labels().await, ["carrier-approved"], "{:?}", world.comments().await);
        assert_eq!(world.commits().await.len(), 1);
        assert!(run.state["github_event"]["brief"] == "Repair it.");
        for request in world.hub.api.requests().await {
            let path = request.url.path();
            if request.method.as_str() != "GET" && path.starts_with(&format!("{REPO}/git/")) {
                assert_eq!(request.headers["authorization"], "Bearer ghs_inst43", "{path}");
            }
        }
        assert!(world.hub.api.calls(OPEN).await.is_empty());
    }
}

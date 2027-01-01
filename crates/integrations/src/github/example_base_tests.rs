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
    workflow_id: String,
}

/// Like a real one that was made from the first version.
const OWN: &str = "dependabot-fix";
const EARLIER: [&str; 2] = [
    include_str!("../../packs/github/earlier/fix-pull-requests-1.yaml"),
    include_str!("../../packs/github/earlier/fix-pull-requests-1b.yaml"),
];

/// The shipped workflow, and those people made from each text of version 1.
pub(super) fn all_workflows() -> impl Iterator<Item = &'static str> {
    std::iter::once(EXAMPLE).chain(EARLIER.into_iter().map(own))
}

/// The first blocks of YAML in docs/github.md after `anchor`.
fn documented<const N: usize>(anchor: &str) -> [Value; N] {
    let docs = include_str!("../../../../docs/github.md").replace('\r', "");
    let section = docs.split_once(anchor).unwrap().1;
    let mut blocks = section.split("```yaml\n").skip(1).map(|part| part.split_once("```").unwrap().0);
    std::array::from_fn(|_| serde_norway::from_str(blocks.next().unwrap()).unwrap())
}

/// What docs/github.md says about the repair of the base branch: steps to add,
/// and routes of steps that are there.
fn recipe() -> (Vec<Value>, Value) {
    let [steps, routes] = documented("{#broken-base-own-workflow}");
    (steps.as_array().unwrap().clone(), routes)
}

/// The same about a branch that is red by itself.
fn red_branch() -> (Vec<Value>, Value) {
    let [steps, routes] = documented("{#red-branch-own-workflow}");
    (steps.as_array().unwrap().clone(), routes)
}

/// The same about what version 4 adds.
fn recipe_4() -> (Vec<Value>, Value) {
    let [steps, routes] = documented("{#own-workflow-4}");
    (steps.as_array().unwrap().clone(), routes)
}

/// The same about what version 6 adds, and the new `max_loops`.
fn recipe_6() -> (Vec<Value>, Value, Value) {
    let [steps, routes, limits] = documented("{#own-workflow-6}");
    (steps.as_array().unwrap().clone(), routes, limits)
}

/// The steps that take the place of `approve`.
fn approval() -> Vec<Value> {
    let [steps] = documented("{#approval-own-workflow}");
    steps.as_array().unwrap().clone()
}

/// What a coder may do.
fn coder_access() -> Value {
    let [access] = documented("A coder needs no more than this");
    access["mcp_access"].clone()
}

/// Who tells coder and reviewer how things run.
fn researcher() -> Value {
    let [place] = documented("{#researcher-own-workflow}");
    place
}

/// A workflow somebody made from the `earlier` version of the shipped one, with
/// what docs/github.md says to add.
fn own(earlier: &str) -> &'static str {
    let (added, routes) = recipe();
    let earlier = earlier.replace('\r', "");
    let texts = [
        ("labels: [carrier-approved]}", "labels: [carrier-approved, carrier-waiting]}"),
        (
            "also fails on the base branch.",
            "also fails on the base branch, unless the request says that this pull request repairs it.",
        ),
        ("      Titles, changelogs", "      {github_event.brief}\n      Titles, changelogs"),
    ];
    let text = texts.iter().fold(earlier, |text, (from, to)| {
        assert!(text.contains(from), "{from}");
        text.replacen(from, to, 1)
    });
    let mut workflow: Value = serde_norway::from_str(&text).unwrap();
    workflow["id"] = json!(OWN);
    let steps = workflow["steps"].as_array_mut().unwrap();
    // How many routes of version 1 go, wherever the new ones come.
    for (id, replaced) in [("synced", 0), ("triage", 2), ("repair", 1), ("decide", 1), ("hand_over", 0)] {
        let step = steps.iter_mut().find(|step| step["id"] == id).unwrap();
        let old = step["routes"].as_array_mut().unwrap();
        let goes = |route: &Value| {
            let when = route["when"].as_str().unwrap_or_default();
            let is_red = id == "triage" && when.contains("== 'red'");
            is_red || when.contains("only_base_failures") || when.contains("blocked_by_repository")
        };
        let at = old.iter().position(goes).unwrap_or(0);
        let before = old.len();
        old.retain(|route| !goes(route));
        assert_eq!(before - old.len(), replaced, "{id}");
        old.splice(at..at, routes[id].as_array().cloned().unwrap_or_default());
    }
    let (more, routes) = recipe_4();
    // How many routes go, and how many stay behind the new one.
    for (id, replaced, behind) in [("triage", 2, 3), ("repair", 3, 0), ("checked", 0, 1), ("workflow_guard", 0, 1)] {
        let step = steps.iter_mut().find(|step| step["id"] == id).unwrap();
        let old = step["routes"].as_array_mut().unwrap();
        let goes = |route: &Value| {
            let when = route["when"].as_str().unwrap_or_default();
            (id == "triage" && when.contains("== 'red'"))
                || (id == "repair" && (when.contains("blocked_by_repository") || route["next"] == "ask"))
        };
        let before = old.len();
        old.retain(|route| !goes(route));
        assert_eq!(before - old.len(), replaced, "{id}");
        let at = old.len() - behind;
        old.splice(at..at, routes[id].as_array().unwrap().iter().cloned());
    }
    let (red, routes) = red_branch();
    for (id, about, replaced) in [("synced", "base_fix", 1), ("triage", "== 'red'", 0)] {
        let step = steps.iter_mut().find(|step| step["id"] == id).unwrap();
        let old = step["routes"].as_array_mut().unwrap();
        let at = old.iter().position(|route| route["when"].as_str().unwrap_or_default().contains(about)).unwrap();
        old.splice(at..at + replaced, routes[id].as_array().unwrap().clone());
    }
    let triage = steps.iter().position(|step| step["id"] == "triage").unwrap();
    steps.splice(triage + 1..triage + 1, more.into_iter().chain(added));
    let (moved, routes, limits) = recipe_6();
    for id in ["validate", "unsolved"] {
        let step = steps.iter_mut().find(|step| step["id"] == id).unwrap();
        let last = step["routes"].as_array_mut().unwrap().last_mut().unwrap();
        assert_eq!(*last, json!({"next": "ask"}), "{id}");
        *last = routes[id][0].clone();
    }
    for id in ["checked", "workflow_guard"] {
        let step = steps.iter_mut().find(|step| step["id"] == id).unwrap();
        let old = step["routes"].as_array_mut().unwrap();
        let about = |route: &&mut Value| route["when"].as_str().unwrap_or_default().contains("rounds_left");
        *old.iter_mut().find(about).unwrap() = routes[id][0].clone();
    }
    let ask = steps.iter_mut().find(|step| step["id"] == "ask").unwrap();
    let text = ask["text"].as_str().unwrap().replace("{needs_human_question}", "{work.explanation}");
    ask["text"] = json!(text + "\n\n{moved.result.reason}");
    steps.extend(moved);
    let approve = steps.iter().position(|step| step["id"] == "approve").unwrap();
    steps.splice(approve..=approve, approval());
    steps.extend(red[1..].iter().cloned());
    steps.insert(1, red[0].clone());
    for (id, limit) in limits.as_object().unwrap() {
        // This one has no steps about forks.
        if let Some(step) = steps.iter_mut().find(|step| step["id"] == *id) {
            step["max_loops"] = limit.clone();
        }
    }
    for step in steps.iter_mut().filter(|step| step["id"] == "validate" || step["id"] == "repair") {
        step["limits"] = json!({"max_review_rounds": 2, "token_budget": 45_000_000, "ask_for_tokens": true});
        if step["id"] == "repair" {
            step["agent_pool"][0]["mcp_access"] = coder_access();
        }
        step["agent_pool"].as_array_mut().unwrap().push(researcher());
        for job in step["plan"].as_array_mut().unwrap() {
            job["helper"] = researcher()["role"].clone();
        }
    }
    steps.iter_mut().find(|step| step["id"] == "check_open").unwrap()["output_key"] = json!("opened");
    Box::leak(serde_norway::to_string(&workflow).unwrap().into_boxed_str())
}

/// The shipped workflow as it ended before it asked people in Approvals, with a
/// comment and a label. That part is no recipe, see `example_ask_tests`.
fn without_asking(mut steps: HashMap<String, Value>) -> HashMap<String, Value> {
    let asking = ["ask_person", "ask_workflow", "look", "which", "needs_approval", "approvable", "resume"];
    let claims = ["claim_commit", "resume_commit", "unclaim", "unclaim_workflow"];
    steps.retain(|id, _| !asking.contains(&id.as_str()) && !claims.contains(&id.as_str()));
    for step in steps.values_mut().filter(|step| step["output_key"] == "told") {
        step.as_object_mut().unwrap().shift_remove("output_key");
        step["next"] = json!("needs_human");
    }
    steps.get_mut("needs_human").unwrap()["next"] = json!("END");
    steps
}

/// Followed to the letter it gives the shipped workflow, but for what is about
/// forks. (Texts for people and agents may differ.)
#[test]
fn the_recipes_give_the_shipped_workflow() {
    let steps = |text: &str| -> HashMap<String, Value> {
        let workflow: Value = serde_norway::from_str(text).unwrap();
        let steps = workflow["steps"].as_array().unwrap().clone();
        steps.into_iter().map(|step| (step["id"].as_str().unwrap().to_owned(), step)).collect()
    };
    let shipped = without_asking(steps(EXAMPLE));
    // Version 6 changed a route of it, and the limits, which are compared below.
    let unsolved = |step: &Value| step["id"] == "unsolved";
    let plain = |step: &Value| with(step.clone(), json!({"text": null, "max_loops": null}));
    let recipe_4 = || recipe_4().0.into_iter().filter(|step| !unsolved(step));
    for step in recipe().0.into_iter().chain(recipe_4()).chain(recipe_6().0).chain(approval()).chain(red_branch().0) {
        assert_eq!(plain(&step), plain(&shipped[step["id"].as_str().unwrap()]));
    }
    // What docs/github.md says about an edit that a person approves.
    let [asks] = documented("**What the rules refuse** can still");
    let all = steps(EXAMPLE);
    let asked = &all["ask_workflow"];
    for field in ["type", "login_required", "about", "output_key"] {
        assert_eq!(asks[0][field], asked[field], "{field}");
    }
    for field in ["type", "repository", "head_sha", "diff"] {
        assert_eq!(asks[0]["interrupt_payload"][field], asked["interrupt_payload"][field], "{field}");
    }
    assert_eq!(all["commit_workflow"]["approved_by"], asks[0]["id"]);
    // Made before carrier had agents of its own.
    let renamed = own(EARLIER[1])
        .replace("agent_id: github-coder", "agent_id: carrier-coder")
        .replace("agent_id: github-reviewer", "agent_id: carrier-validator");
    let made = steps(&renamed);
    let mut lacks: Vec<&str> = shipped.keys().filter(|id| !made.contains_key(*id)).map(String::as_str).collect();
    lacks.sort_unstable();
    assert_eq!(lacks, ["forward", "forwarded", "tell_forward"]);
    for (id, made) in &made {
        let shipped = &shipped[id];
        for field in [
            "operation",
            "github_fallback_app",
            "expected_head_sha",
            "output_key",
            "next",
            "labels",
            "limits",
            "since",
            "max_loops",
        ] {
            assert_eq!(made[field], shipped[field], "{id}: {field}");
        }
        let routes = |step: &Value| -> Vec<Value> {
            let all = step["routes"].as_array().cloned().unwrap_or_default();
            all.into_iter().filter(|route| !route["when"].as_str().unwrap_or_default().contains("upstream")).collect()
        };
        assert_eq!(routes(made), routes(shipped), "{id}");
    }
    let coder = |steps: &HashMap<String, Value>| steps["repair"]["agent_pool"][0].clone();
    assert_eq!(coder(&made), coder(&shipped));
    for id in ["validate", "repair"] {
        let place = |steps: &HashMap<String, Value>| steps[id]["agent_pool"].as_array().unwrap().last().cloned();
        assert_eq!(place(&made), place(&shipped), "{id}");
        let helpers = |steps: &HashMap<String, Value>| -> Vec<Value> {
            steps[id]["plan"].as_array().unwrap().iter().map(|job| job["helper"].clone()).collect()
        };
        assert_eq!(helpers(&made), helpers(&shipped), "{id}");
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
        Self { world, store, runs, router: Arc::new(router), workflow_id }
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

impl Flow {
    /// The last check of `staging` failed: a build that no pull request has.
    async fn red_branch(&self) {
        let deploy = with(lint(6, "failure", 0), json!({"name": "deploy"}));
        self.world.hub.checks("tip", json!([deploy]));
        let rule = json!({"name": "red staging", "events": ["check_run"], "pull_request": false,
            "branches": ["staging"], "conclusions": ["failure", "timed_out"],
            "repos": ["acme/api"], "action": "workflow", "workflow_id": self.workflow_id});
        self.world.hub.policy(json!({ "rules": [rule] })).await;
        let payload = json!({
            "action": "completed", "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
            "check_run": {"name": "deploy", "head_sha": "tip", "status": "completed", "conclusion": "failure",
                          "check_suite": {"head_branch": "staging"}, "pull_requests": []},
        });
        for _ in 0..2 {
            let decision = self.router.receive("check_run", None, &payload).await.unwrap();
            let Decision::Route { installation, events } = decision else { panic!("not routed") };
            self.router.route(installation, events).await.unwrap();
            self.runs.idle().await;
        }
        assert_eq!(self.world.hub.api.calls(OPEN).await.len(), 1);
        assert!(self.ended().await.iter().all(|status| *status == RunStatus::Completed));
    }

    /// What the checks of the repair say while it has `files` changed files.
    fn repair_is(&self, sha: &str, files: u64, conclusion: &str) {
        let mut nine = with(repair(sha), json!({"changed_files": files}));
        nine["head"]["ref"] = json!("carrier/fix-base-tip");
        self.world.hub.pulls(&[nine]);
        self.world.hub.compared("tip", sha, 0);
        self.world.hub.checks(sha, json!([lint(9, conclusion, 0)]));
    }
}

/// Two merges that do not fit together: nobody is blocked by it yet.
#[tokio::test]
async fn a_branch_that_is_red_by_itself_is_repaired() {
    for workflow in [EXAMPLE, own(EARLIER[1])] {
        let flow = Flow::of(workflow).await;
        flow.red_branch().await;
        flow.repair_is("merged", 0, "failure");
        flow.world.visit("repair", |hub| {
            let mut nine = with(repair("fixed"), json!({"changed_files": 1}));
            nine["head"]["ref"] = json!("carrier/fix-base-tip");
            hub.pulls(&[nine]);
            hub.compared("tip", "fixed", 0);
            hub.checks("fixed", json!([lint(9, "success", 0)]));
            answer(true, json!({"coder": coder(Some("fixed")), "qa": qa("pass")}))
        });
        assert_eq!(flow.reconcile().await, (json!(1), json!(0)));
        flow.world.assert_visited();
        assert_eq!(flow.world.labels_of(9).await, ["carrier-fixing", "carrier-approved"]);
    }
}

/// A deployment failed. An agent would search the code for nothing.
#[tokio::test]
async fn what_no_commit_can_repair_goes_to_a_person_without_an_agent() {
    let flow = Flow::new().await;
    flow.red_branch().await;
    flow.repair_is("merged", 0, "success");
    // No agent is scripted.
    assert_eq!(flow.reconcile().await, (json!(1), json!(0)));
    assert_eq!(flow.world.labels_of(9).await, ["carrier-fixing", "carrier-needs-human"]);
    let told = &flow.world.hub.api.bodies(&format!("POST {REPO}/issues/9/comments")).await[0]["body"];
    assert!(told.as_str().unwrap().contains("deploy"), "{told}");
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

#[tokio::test]
async fn what_fails_on_a_fork_too_does_not_stop_its_update() {
    let world = world_of(EXAMPLE).await;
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

#[path = "example_withdrawn_tests.rs"]
mod withdrawn;

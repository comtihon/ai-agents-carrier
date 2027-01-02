//! The workflows in `packs/github`: they can be saved, and pull requests
//! take the right way through them. Agents are scripted, the rest is real.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carrier_core::model::{Caller, Run, RunStatus, WorkflowDefinition};
use carrier_core::ports::{AccessPolicy, MaintenanceJob, StartRun};
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Object, Result, Value};
use carrier_dynamic::DynamicConfig;
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_steps::notify::{NotifyConfig, SuspensionNotifier};
use carrier_steps::HumanApproval;
use carrier_store::Store;
use carrier_workflow::{Compiler, Definitions, RunConfig, RunDeps, RunService, StepRegistry};

use super::fixture::{check, pull, with, Hub, BRANCH_PATH, REPO, SECOND};
use super::router::{Decision, Outcome, Router};
use super::{GitHubStep, GitHubTrigger};
use crate::git::GitStep;
use crate::testing::{clients, object, MemoryKv, Secrets};

const EXAMPLE: &str = include_str!("../../packs/github/fix-pull-requests.yaml");
const FILE: &str = "100644";

struct Everybody;

impl AccessPolicy for Everybody {
    fn can_see(&self, _: &Caller, _: &WorkflowDefinition) -> bool {
        true
    }

    fn can_manage_integration(&self, _: &Caller, _: &str) -> bool {
        true
    }
}

/// What a dynamic step does when it is visited: change GitHub, answer.
type Visit = Box<dyn FnOnce(&Hub) -> Result<Object, NodeError> + Send>;
type Script = Arc<Mutex<HashMap<String, VecDeque<Visit>>>>;
/// Deliveries that arrive while an agent works.
type Mail = Arc<Mutex<Vec<(Arc<Router>, Value)>>>;

/// Calls of `merge_base_branch` the next agent makes first, and the answers.
type Merges = Arc<Mutex<(Vec<Value>, Vec<Result<Value>>)>>;

/// What single jobs got as `context`, for each visit of a dynamic step.
type Contexts = Arc<Mutex<Vec<BTreeMap<String, String>>>>;

/// `dynamic` with its real configuration and scripted agents.
#[derive(Clone)]
struct Agents {
    hub: Arc<Hub>,
    script: Script,
    mail: Mail,
    merges: Merges,
    contexts: Contexts,
    step: String,
    config: Arc<DynamicConfig>,
}

impl StepType for Agents {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "dynamic", label: "Dynamic", integration: None, trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits { multi_route: true, uncounted: true, ..Traits::default() }
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let config = Arc::new(DynamicConfig::of(step)?);
        Ok(Arc::new(Self { step: step.id.clone(), config, ..self.clone() }))
    }
}

#[async_trait]
impl Node for Agents {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        self.contexts.lock().unwrap().push(self.config.contexts(&ctx.state));
        let calls = std::mem::take(&mut self.merges.lock().unwrap().0);
        for call in calls {
            let answer = self.merge(call).await;
            self.merges.lock().unwrap().1.push(answer);
        }
        let visit = self.script.lock().unwrap().get_mut(&self.step).and_then(VecDeque::pop_front);
        let visit = visit.unwrap_or_else(|| panic!("nobody expected '{}' to start", self.step));
        let outcome = visit(&self.hub).map(NodeOutcome::Done);
        let mail = std::mem::take(&mut *self.mail.lock().unwrap());
        for (router, payload) in mail {
            deliver(&router, &payload).await;
        }
        outcome
    }
}

/// Route a `pull_request` event.
async fn deliver(router: &Router, payload: &Value) -> Vec<Outcome> {
    match router.receive("pull_request", None, payload).await.unwrap() {
        Decision::Route { installation, events } => router.route(installation, events).await.unwrap(),
        Decision::Answer(answer) => panic!("not routed: {answer:?}"),
    }
}

struct World {
    hub: Arc<Hub>,
    script: Script,
    mail: Mail,
    merges: Merges,
    contexts: Contexts,
    /// Of the pull request.
    author: &'static str,
    workflow: &'static str,
}

impl World {
    /// Pull request 7 is up to date and `checks` ran on its head `abc123`.
    async fn new(checks: Value) -> Self {
        Self::on(Hub::start().await, checks)
    }

    fn on(hub: Hub, checks: Value) -> Self {
        hub.diverged(&[("a", FILE, "1\n")], &[("a", FILE, "2\n")], &[("a", FILE, "3\n")]);
        hub.head("abc123", json!(true));
        hub.compared("tip", "abc123", 0);
        hub.checks("abc123", checks);
        hub.checks("tip", json!([check("deploy", "failure"), check("test", "success")]));
        let issue = format!("{REPO}/issues/7");
        hub.api
            .on(&format!("POST {issue}/labels"), 200, json!([]))
            .on(&format!("POST {issue}/comments"), 201, json!({"id": 1}))
            .on(&format!("DELETE {issue}/labels/carrier%2Dneeds%2Dhuman"), 200, json!([]))
            .on(&format!("DELETE {issue}/labels/carrier%2Dfixing"), 200, json!([]));
        let (script, mail, merges) = (Script::default(), Mail::default(), Merges::default());
        let contexts = Contexts::default();
        Self { hub: Arc::new(hub), script, mail, merges, contexts, author: "dependabot[bot]", workflow: EXAMPLE }
    }

    fn visit(&self, step: &str, visit: impl FnOnce(&Hub) -> Result<Object, NodeError> + Send + 'static) {
        self.script.lock().unwrap().entry(step.into()).or_default().push_back(Box::new(visit));
    }

    async fn run(&self) -> Run {
        let payload = json!({"repo": "acme/api", "pr_number": 7, "installation_id": "42", "base_branch": "staging",
                             "pr_author": self.author});
        self.run_for(payload).await
    }

    /// The workflow, stored and ready to run.
    async fn service(&self) -> (Store, Arc<RunService>, String) {
        let agents = Agents {
            hub: self.hub.clone(),
            script: self.script.clone(),
            mail: self.mail.clone(),
            merges: self.merges.clone(),
            contexts: self.contexts.clone(),
            step: String::new(),
            config: Arc::default(),
        };
        let mut registry = StepRegistry::new();
        let notifier = SuspensionNotifier::new(
            clients().trusted,
            None,
            Arc::new(Secrets::default()),
            Arc::new(MemoryKv::default()),
            None,
            NotifyConfig::default(),
        );
        let types: [Arc<dyn StepType>; 5] = [
            Arc::new(HumanApproval::new(Arc::new(notifier))),
            Arc::new(GitHubTrigger::new(self.hub.github.clone())),
            Arc::new(GitHubStep::new(self.hub.github.clone(), self.hub.effects.clone())),
            Arc::new(GitStep::new(vec![self.hub.github.clone()])),
            Arc::new(agents),
        ];
        types.into_iter().for_each(|step_type| registry.register(step_type).unwrap());
        let compiler = Compiler::new(Arc::new(registry), None);
        let store = Store::memory();
        let deps = RunDeps {
            runs: store.runs(),
            workflows: store.repository(),
            checkpoints: store.checkpointer(),
            values: store.key_values(),
            leases: store.leases(),
            compiler: compiler.clone(),
            outputs: None,
            access: Arc::new(Everybody),
            runtimes: Vec::new(),
            listeners: Vec::new(),
        };
        let example = self.workflow.replace("wait_seconds: 3600", "wait_seconds: 2");
        let example = example.replace("app: workflows", &format!("app: {SECOND}"));
        let mut workflow: WorkflowDefinition = serde_norway::from_str(&example).unwrap();
        let waits = |step: &&mut Step| {
            step.config.get("wait_for_checks") == Some(&json!(true))
                || ["retry_checks", "sync_branch"].iter().any(|name| step.config.get("operation") == Some(&json!(name)))
        };
        for step in workflow.steps.iter_mut().filter(waits) {
            step.config.insert("poll_seconds".into(), json!(1));
        }
        Definitions::new(compiler, None).prepare(&Caller::System, &mut workflow).await.unwrap();
        store.repository().put(&workflow).await.unwrap();
        (store, Arc::new(RunService::new(deps, RunConfig::new("test"))), workflow.id)
    }

    async fn run_for(&self, payload: Value) -> Run {
        let (store, _, id) = self.begun(payload).await;
        let run = store.runs().get(&id).await.unwrap().unwrap();
        self.assert_visited();
        assert!(self.workflow != EXAMPLE || self.released().await, "the claim was left behind");
        run
    }

    /// A run that ended or waits for a person.
    async fn begun(&self, payload: Value) -> (Store, Arc<RunService>, String) {
        let (store, runs, workflow_id) = self.service().await;
        let request =
            StartRun { workflow_id, state: object(json!({ "trigger_payload": payload })), ..StartRun::default() };
        let id = runs.start_as(&Caller::System, request).await.unwrap().id;
        runs.idle().await;
        (store, runs, id)
    }

    fn assert_visited(&self) {
        let left: Vec<String> = self
            .script
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, visits)| !visits.is_empty())
            .map(|(s, _)| s.clone())
            .collect();
        assert!(left.is_empty(), "never started: {left:?}");
    }

    async fn released(&self) -> bool {
        !self.hub.api.calls(&format!("DELETE {REPO}/issues/7/labels/carrier%2Dfixing")).await.is_empty()
    }

    /// Labels added after the claim.
    async fn labels(&self) -> Vec<String> {
        let added = self.hub.api.bodies(&format!("POST {REPO}/issues/7/labels")).await;
        added.iter().skip(1).map(|body| body["labels"][0].as_str().unwrap().to_owned()).collect()
    }

    /// For people; what the merge workflow reads is in [`Self::records`].
    async fn comments(&self) -> Vec<String> {
        self.said().await.into_iter().filter(|text| !text.starts_with("<!-- carrier:approved")).collect()
    }

    /// The first lines of carrier's approvals.
    async fn records(&self) -> Vec<String> {
        let all = self.said().await.into_iter().filter(|text| text.starts_with("<!-- carrier:approved"));
        all.map(|text| text.lines().next().unwrap().to_owned()).collect()
    }

    async fn said(&self) -> Vec<String> {
        let comments = self.hub.api.bodies(&format!("POST {REPO}/issues/7/comments")).await;
        comments.iter().map(|body| body["body"].as_str().unwrap().to_owned()).collect()
    }

    /// How a run stands that needs a person and did not fail: the shipped
    /// workflow waits for the answer, those of people end with the comment.
    fn left_to_a_person(&self) -> RunStatus {
        if self.workflow == EXAMPLE {
            RunStatus::WaitingApproval
        } else {
            RunStatus::Completed
        }
    }

    /// It was handed to a person with this one comment.
    async fn asked(&self, why: &str) {
        assert_eq!(self.labels().await, ["carrier-needs-human"]);
        let comments = self.comments().await;
        assert!(comments.len() == 1 && comments[0].contains(why), "{why}: {comments:?}");
    }
}

fn answer(approved: bool, jobs: Value) -> Result<Object, NodeError> {
    let question = (!approved).then_some("Which version do you want?");
    let work =
        json!({"status": "completed", "summary": "QA: PASS", "error": null, "jobs": jobs, "explanation": question});
    Ok(object(json!({"work": work, "approved": approved, "needs_human_question": question})))
}

fn qa(verdict: &str) -> Value {
    let output = json!({"verdict": verdict, "summary": "QA: PASS"});
    json!({"category": "validation", "agent_id": "tester", "status": "finished", "output": output})
}

fn coder(head: Option<&str>) -> Value {
    let output = json!({"summary": "done", "head_sha": head});
    json!({"category": "execution", "agent_id": "coder", "status": "finished", "output": output})
}

/// The branch is at `sha` now, up to date and green.
fn pushed(hub: &Hub, sha: &str) {
    hub.head(sha, json!(true));
    hub.compared("tip", sha, 0);
    hub.checks(sha, json!([check("test", "success")]));
}

fn green() -> Value {
    json!([check("test", "success")])
}

fn red() -> Value {
    json!([check("test", "failure"), check("deploy", "failure")])
}

#[tokio::test]
async fn a_green_update_needs_only_qa() {
    let world = World::new(green()).await;
    world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    let run = world.run().await;
    assert_eq!((run.status, world.labels().await), (RunStatus::Completed, vec!["carrier-approved".to_owned()]));
    assert!(world.comments().await.is_empty());
    assert_eq!(world.records().await, ["<!-- carrier:approved head=abc123 base=staging -->"]);
}

#[tokio::test]
async fn a_problem_qa_finds_goes_to_a_coder() {
    let world = World::new(green()).await;
    world.visit("validate", |_| answer(false, json!({"qa": qa("fail")})));
    world.visit("repair", |hub| {
        pushed(hub, "fixed");
        answer(true, json!({"coder": coder(Some("fixed")), "qa": qa("pass")}))
    });
    world.run().await;
    assert_eq!(world.labels().await, ["carrier-approved"]);
}

#[tokio::test]
async fn a_red_update_goes_to_a_coder_at_once() {
    let world = World::new(red()).await;
    world.visit("repair", |hub| {
        pushed(hub, "fixed");
        answer(true, json!({"coder": coder(Some("fixed")), "qa": qa("pass")}))
    });
    world.run().await;
    assert_eq!(world.labels().await, ["carrier-approved"]);
}

/// Its author asked for a repair, and people approve it.
#[tokio::test]
async fn a_pull_request_of_a_person_gets_no_approval_label() {
    let world = World { author: "ada", ..World::new(red()).await };
    world.visit("repair", |hub| {
        pushed(hub, "fixed");
        answer(true, json!({"coder": coder(Some("fixed")), "qa": qa("pass")}))
    });
    let run = world.run().await;
    assert_eq!(run.status, RunStatus::Completed);
    assert!(world.labels().await.is_empty() && world.comments().await.is_empty());
}

#[tokio::test]
async fn only_the_verdict_of_the_last_validation_counts() {
    // The text says "QA: PASS" in every case.
    let jobs = [
        json!({"coder": coder(Some("abc123")), "qa": qa("fail")}),
        json!({"coder": coder(Some("abc123")), "qa": qa("pass"), "qa-2": qa("fail")}),
        json!({"coder": coder(Some("abc123")), "qa": with(qa("pass"), json!({"status": "cancelled"}))}),
        json!({"coder": coder(Some("abc123"))}),
    ];
    for jobs in jobs {
        let world = World::new(red()).await;
        world.visit("repair", move |_| answer(true, jobs));
        world.run().await;
        world.asked("carrier needs a person").await;
    }
}

#[tokio::test]
async fn checks_that_turn_red_after_qa_passed_go_to_a_coder() {
    let world = World::new(green()).await;
    world.visit("validate", |hub| {
        hub.checks("abc123", red());
        answer(true, json!({"qa": qa("pass")}))
    });
    world.visit("repair", |hub| {
        pushed(hub, "fixed");
        answer(true, json!({"coder": coder(Some("fixed")), "qa": qa("pass")}))
    });
    world.run().await;
    assert_eq!(world.labels().await, ["carrier-approved"]);
}

#[tokio::test]
async fn checks_that_never_finish_fail_the_run_and_ask_nobody() {
    let world = World::new(json!([{"name": "test", "status": "in_progress", "app": {"slug": "github-actions"}}])).await;
    let run = world.run().await;
    assert_eq!(run.status, RunStatus::Failed);
    assert!(world.labels().await.is_empty(), "{:?}", world.labels().await);
}

#[tokio::test]
async fn questions_reach_a_person() {
    let world = World::new(red()).await;
    world.visit("repair", |_| answer(false, json!({"coder": coder(None)})));
    let run = world.run().await;
    assert_eq!(run.status, RunStatus::WaitingApproval);
    world.asked("Which version do you want?").await;
}

#[tokio::test]
async fn failures_of_the_base_branch_start_no_agent() {
    let world = World::new(json!([check("deploy", "failure"), check("test", "success")])).await;
    world.run().await;
    world.asked("also fail on staging").await;
}

#[tokio::test]
async fn a_conflict_in_code_is_resolved_by_a_coder() {
    let world = World::new(green()).await;
    world.hub.head("abc123", json!(false));
    world.hub.compared("tip", "abc123", 1);
    world.visit("repair", |hub| {
        pushed(hub, "merged");
        answer(true, json!({"coder": coder(Some("merged")), "qa": qa("pass")}))
    });
    world.run().await;
    assert_eq!(world.labels().await, ["carrier-approved"]);
}

#[tokio::test]
async fn a_branch_carrier_must_not_write_to_matters_only_if_it_cannot_be_merged() {
    for (mergeable, asked) in [(false, true), (true, false)] {
        let world = World::new(green()).await;
        world.hub.head("abc123", json!(mergeable));
        world.hub.compared("tip", "abc123", 1);
        world.hub.api.on(&format!("GET {REPO}/branches/{BRANCH_PATH}"), 200, json!({"protected": true}));
        if !asked {
            world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
        }
        world.run().await;
        if asked {
            world.asked("protected branch").await;
        } else {
            assert_eq!(world.labels().await, ["carrier-approved"]);
        }
    }
}

#[tokio::test]
async fn a_problem_of_the_repository_is_reported_once() {
    let world = World::new(red()).await;
    world.visit("repair", |_| {
        let mut result = answer(false, json!({"coder": coder(None)}))?;
        result["work"]["blocked_by_repository"] = json!("the secret scan fails for an old commit");
        Ok(result)
    });
    world.run().await;
    world.asked("the secret scan fails for an old commit").await;
}

#[tokio::test]
async fn a_head_qa_did_not_see_has_to_pass_first() {
    // Somebody pushed while QA was at work.
    let world = World::new(green()).await;
    world.visit("validate", |hub| {
        pushed(hub, "newer");
        answer(true, json!({"qa": qa("pass")}))
    });
    world.visit("validate", |_| answer(false, json!({"qa": qa("unclear")})));
    world.run().await;
    world.asked("carrier needs a person").await;

    // The coder does not say which commit it left.
    let world = World::new(red()).await;
    world.visit("repair", |hub| {
        pushed(hub, "fixed");
        answer(true, json!({"coder": coder(None), "qa": qa("pass")}))
    });
    world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    world.run().await;
    assert_eq!(world.labels().await, ["carrier-approved"]);
}

#[tokio::test]
async fn a_base_branch_that_moves_costs_no_second_validation() {
    let world = World::new(green()).await;
    world.visit("validate", |hub| {
        hub.compared("tip", "abc123", 3);
        answer(true, json!({"qa": qa("pass")}))
    });
    world.run().await;
    assert_eq!(world.labels().await, ["carrier-approved"]);
    assert!(world.hub.api.calls(&format!("PUT {REPO}/pulls/7/update-branch")).await.is_empty());
}

#[tokio::test]
async fn a_conflict_that_appears_during_the_validation_is_resolved_before_the_approval() {
    let world = World::new(green()).await;
    world.visit("validate", |hub| {
        hub.head("abc123", json!(false));
        hub.compared("tip", "abc123", 1);
        answer(true, json!({"qa": qa("pass")}))
    });
    world.visit("repair", |hub| {
        pushed(hub, "merged");
        answer(true, json!({"coder": coder(Some("merged")), "qa": qa("pass")}))
    });
    world.run().await;
    assert_eq!(world.labels().await, ["carrier-approved"]);
}

#[tokio::test]
async fn a_push_right_before_the_approval_counts_too() {
    let world = World::new(red()).await;
    world.visit("repair", |hub| {
        pushed(hub, "fixed");
        // While the last step waits for the checks of the coder's commit.
        hub.checks("fixed", json!([{"name": "test", "status": "in_progress", "app": {"slug": "github-actions"}}]));
        let mut pr = pull();
        pr["head"]["sha"] = json!("newer");
        hub.checks("newer", green());
        hub.compared("tip", "newer", 0);
        hub.api.when(&format!("GET {REPO}/commits/fixed/check-runs"), &format!("GET {REPO}/pulls/7"), 200, pr);
        answer(true, json!({"coder": coder(Some("fixed")), "qa": qa("pass")}))
    });
    world.visit("validate", |_| answer(false, json!({"qa": qa("unclear")})));
    world.run().await;
    world.asked("carrier needs a person").await;
}

#[tokio::test]
async fn an_endless_race_ends() {
    let world = World::new(green()).await;
    // As often as `sync_first` may run.
    for round in 1..=6 {
        world.visit("validate", move |hub| {
            pushed(hub, &format!("push{round}"));
            answer(true, json!({"qa": qa("pass")}))
        });
    }
    let run = world.run().await;
    assert_eq!(run.status, RunStatus::Failed);
    assert!(world.labels().await.is_empty());
    assert!(world.comments().await[0].contains("max_loops"));
}

#[tokio::test]
async fn a_cancelled_run_releases_the_claim_and_says_nothing_about_a_closed_pull_request() {
    let world = World::new(green()).await;
    world.visit("validate", |hub| {
        hub.pulls(&[with(pull(), json!({"state": "closed", "merged": true}))]);
        answer(true, json!({"qa": qa("pass")}))
    });
    assert_eq!(world.run().await.status, RunStatus::Cancelled);
    assert!(world.labels().await.is_empty() && world.comments().await.is_empty());

    let world = World::new(green()).await;
    world.visit("validate", |_| Err(NodeError::CancelRun("stopped".into())));
    assert_eq!(world.run().await.status, RunStatus::Cancelled);
    assert!(world.labels().await.is_empty());
}

#[path = "example_review_tests.rs"]
mod reviews;

#[path = "example_push_tests.rs"]
mod pushes;

#[path = "example_fork_tests.rs"]
mod forks;

#[path = "example_conflict_tests.rs"]
mod conflicts;

#[path = "example_moved_tests.rs"]
mod moved_base;

#[path = "example_workflow_tests.rs"]
mod workflow_files;

#[path = "example_infrastructure_tests.rs"]
mod infrastructure;

#[path = "example_base_tests.rs"]
mod broken_base;

#[path = "example_approval_tests.rs"]
mod approvals;

#[path = "example_ask_tests.rs"]
mod asking;

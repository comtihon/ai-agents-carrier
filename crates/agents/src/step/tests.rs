use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carrier_core::interrupt::Resume;
use carrier_core::model::{Run, RunStatus, RuntimeKind, WorkflowDefinition};
use carrier_core::ports::{
    AgentOutput, AgentRuntime, AgentTask, ChatAddon, Launched, LeaseStore, Notifier, RunResumer, Suspension, Usage,
};
use carrier_core::step::{BuildContext, Step, StepType};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use chrono::Utc;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::limits::{LimitKind, LimitPolicy, UsageLimit};
use crate::model::{edit, AgentTaskRecord, QuotaLock, TaskStatus};
use crate::quota::{Capacity, QuotaQueue, QuotaRelease};
use crate::runtimes::{LaunchOptions, Runtimes};
use crate::testing::{agent_with, Bench, GitHub, Memory, Secrets};

#[path = "metering_tests.rs"]
mod metering;
#[path = "waits_tests.rs"]
mod waits;

/// Runs a step again whenever it asks for that, as the engine does.
struct Looped(Arc<dyn Node>);

#[async_trait]
impl Node for Looped {
    async fn run(&self, mut ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        loop {
            let again = ctx.clone();
            match self.0.run(ctx).await? {
                NodeOutcome::Again { scratch, .. } => {
                    ctx = NodeContext { scratch: Some(scratch), resume: None, recovered: false, ..again };
                }
                outcome => return Ok(outcome),
            }
        }
    }
}

/// Ends launches as scripted, keeping the task records the way runtimes do.
struct Scripted {
    ends: Mutex<VecDeque<Result<Launched>>>,
    tasks: Mutex<Vec<AgentTask>>,
    bench: Arc<Bench>,
}

fn finished(output: Value) -> Result<Launched> {
    let fields = output.as_object().unwrap().clone();
    Ok(Launched::Finished(AgentOutput { text: String::new(), fields, usage: Usage::default(), workspace: None }))
}

fn exhausted() -> Result<Launched> {
    let limit = UsageLimit::new(LimitKind::UsageLimit, "limit reached", None, Utc::now(), &LimitPolicy::default());
    Err(limit.into_error())
}

#[async_trait]
impl AgentRuntime for Scripted {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::K8s
    }

    async fn launch(&self, task: AgentTask, _: CancellationToken) -> Result<Launched> {
        let options: LaunchOptions = serde_json::from_value(Value::Object(task.options.clone())).unwrap();
        self.tasks.lock().unwrap().push(task);
        let end = self.ends.lock().unwrap().pop_front().unwrap();
        let (status, outputs) = match &end {
            Ok(Launched::Finished(output)) => {
                (TaskStatus::Finished, vec![json!({ "type": "final", "content": output.fields })])
            }
            Ok(Launched::Detached { .. }) => (TaskStatus::Working, vec![]),
            Ok(Launched::Again { .. }) => return end,
            Ok(Launched::Question { .. }) | Err(Error::Exhausted(_)) => (TaskStatus::Limited, vec![]),
            Err(_) => (TaskStatus::Failed, vec![]),
        };
        let change = |record: &mut AgentTaskRecord| {
            record.status = status;
            record.outputs.clone_from(&outputs);
            true
        };
        edit(&*self.bench.desk.tasks, &options.task_id, change).await.unwrap();
        end
    }

    async fn is_alive(&self, _: &str) -> bool {
        true
    }

    async fn cleanup(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

struct NoPools;

#[async_trait]
impl Capacity for NoPools {
    async fn has_capacity(&self, _: &str) -> Result<bool> {
        Ok(false)
    }
}

struct Quiet;

#[async_trait]
impl Notifier for Quiet {
    async fn questions(&self, at: Suspension<'_>, _: &ChatAddon, _: &[String]) -> Object {
        Object::from_iter([("_slack_ask_context_ts".to_owned(), at.step_id.into())])
    }
    async fn decisions(&self, _: Suspension<'_>, _: &ChatAddon, _: &Object) -> Object {
        Object::new()
    }
}

/// Every run waits for its quota and can be resumed.
#[async_trait]
impl RunResumer for Quiet {
    async fn resume(&self, _: &str, _: Option<&str>, _: Resume) -> Result<()> {
        Ok(())
    }
    async fn status(&self, _: &str) -> Result<Option<RunStatus>> {
        Ok(Some(RunStatus::WaitingQuota))
    }
}

struct Trial {
    bench: Arc<Bench>,
    runtime: Arc<Scripted>,
    agents: AgentExecutor,
    step: AgentStep,
    queue: QuotaQueue,
}

async fn trial(ends: impl IntoIterator<Item = Result<Launched>>) -> Trial {
    let bench = Arc::new(Bench::new().await);
    let agent = agent_with("a", json!({"default_runtime": "k8s", "protocol": "acp"}));
    bench.agents.insert(&agent).await.unwrap();
    let ends = Mutex::new(ends.into_iter().collect());
    let runtime = Arc::new(Scripted { ends, tasks: Mutex::default(), bench: bench.clone() });
    let queue = QuotaQueue::new(Arc::new(bench.store.repository::<QuotaLock>()), Arc::new(NoPools));
    let agents = AgentExecutor {
        desk: bench.desk.clone(),
        agents: bench.agents.clone(),
        runners: bench.runners.clone(),
        hub: bench.hub.clone(),
        runtimes: Runtimes::new(vec![runtime.clone()]),
        provisions: Provisions {
            registry: Arc::default(),
            secrets: Arc::new(Secrets(&[])),
            github: Arc::new(GitHub),
            git: Arc::new(GitHub),
            memory: Arc::new(Memory),
        },
    };
    let step = AgentStep::new(QueuedExecutor { agents: agents.clone(), queue: queue.clone() }, Arc::new(Quiet));
    Trial { bench, runtime, agents, step, queue }
}

fn context(state: Value) -> NodeContext {
    NodeContext {
        run_id: "r".into(),
        node: "s".into(),
        id: 1,
        state: Arc::new(state.as_object().unwrap().clone()),
        visit: 1,
        attempt: 1,
        resume: None,
        scratch: None,
        recovered: false,
        lease: 0,
        cancel: CancellationToken::new(),
    }
}

impl Trial {
    fn node_in(&self, fields: Value, workflow: Value) -> Arc<dyn Node> {
        Arc::new(Looped(self.bare_node(fields, workflow)))
    }

    fn bare_node(&self, fields: Value, workflow: Value) -> Arc<dyn Node> {
        let mut step = json!({ "id": "s", "type": "langgraph-agent", "agent_id": "a" });
        step.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        let step: Step = serde_json::from_value(step).unwrap();
        let mut definition = json!({ "id": "w", "name": "w", "steps": [] });
        definition.as_object_mut().unwrap().extend(workflow.as_object().unwrap().clone());
        let workflow: WorkflowDefinition = serde_json::from_value(definition).unwrap();
        self.step.build(&step, &BuildContext { workflow: &workflow }).unwrap()
    }

    fn node(&self, fields: Value) -> Arc<dyn Node> {
        self.node_in(fields, json!({ "fail_on_quota": false }))
    }

    fn input(&self, launch: usize) -> Value {
        let tasks = self.runtime.tasks.lock().unwrap();
        tasks[launch].options["input"].clone()
    }

    fn launches(&self) -> usize {
        self.runtime.tasks.lock().unwrap().len()
    }
}

fn done(outcome: Result<NodeOutcome, NodeError>) -> Value {
    match outcome {
        Ok(NodeOutcome::Done(update)) => json!(update),
        other => panic!("{other:?}"),
    }
}

/// The same step, resumed from what it suspended with.
fn resumed(state: Value, outcome: NodeOutcome, value: Resume) -> (Value, NodeContext) {
    let NodeOutcome::Suspend { interrupt, update, scratch } = outcome else { panic!("{outcome:?}") };
    let ctx = NodeContext { resume: Some(json!(value)), scratch, ..context(state) };
    (json!({ "kind": interrupt.kind, "payload": interrupt.payload, "update": update }), ctx)
}

#[tokio::test]
async fn the_output_is_mapped_and_the_input_is_the_state() {
    let trial = trial([finished(json!({"result": "ok", "pr": 5}))]).await;
    let node = trial.node(json!({"output_mapping": {"pr": "number"}}));
    let update = done(node.run(context(json!({"request": "go", "x": 1, "_internal": 2}))).await);
    assert_eq!(update["number"], 5);
    assert_eq!(trial.input(0), json!({"request": "go", "x": 1}));
    let prompt = trial.runtime.tasks.lock().unwrap()[0].prompt.clone();
    assert!(prompt.starts_with("go") && prompt.contains("## x\n1"), "{prompt}");
    let record = &trial.bench.records().await[0];
    assert_eq!((record.run_id.as_str(), record.step_id.as_str(), record.visit), ("r", "s", 1));
    // Its grants end with the attempt.
    assert_eq!(*trial.bench.grants.revoked.lock().unwrap(), std::slice::from_ref(&record.id));
}

#[tokio::test]
async fn templates_and_mappings_make_the_input() {
    for (fields, expected) in [
        (json!({"input_mapping": {"x": "number", "missing": "y"}}), json!({"number": 1})),
        (json!({"user_template": "Fix {x}"}), json!({"request": "Fix 1"})),
        (json!({"user_template": "Fix {x}", "input_mapping": {"b": "b"}}), json!({"b": 2, "request": "Fix 1"})),
    ] {
        let trial = trial([finished(json!({"result": "ok"}))]).await;
        done(trial.node(fields).run(context(json!({"request": "go", "x": 1, "b": 2}))).await);
        assert_eq!(trial.input(0), expected);
    }
}

#[tokio::test]
async fn a_loop_shows_the_agent_what_it_did() {
    let trial = trial([finished(json!({"result": "first"})), finished(json!({"result": "second"}))]).await;
    let node = trial.node(json!({}));
    done(node.run(context(json!({"request": "one"}))).await);
    done(node.run(NodeContext { visit: 2, ..context(json!({"request": "two"})) }).await);
    let previous = &trial.input(1)["previous_task"];
    assert_eq!((&previous["input"]["request"], &previous["output"]["result"]), (&json!("one"), &json!("first")));
}

#[tokio::test]
async fn a_failure_ends_the_step_the_way_it_is_configured() {
    let broken = || Err(Error::Upstream("[step 's'] agent died".into()));
    let trial = trial([broken(), broken()]).await;
    let failed = trial.node(json!({})).run(context(json!({}))).await.unwrap();
    let NodeOutcome::Failed { update, error } = failed else { panic!("{failed:?}") };
    assert_eq!((error.as_str(), &update["error"]), ("[step 's'] agent died", &json!("[step 's'] agent died")));

    let soft = trial.node(json!({"ignore_errors": true, "output_key": "out"})).run(context(json!({}))).await.unwrap();
    let NodeOutcome::SoftFailed { update, .. } = soft else { panic!("{soft:?}") };
    assert_eq!(update["out"], json!({"error": "[step 's'] agent died", "ok": false}));
}

#[tokio::test]
async fn an_unmet_criterion_keeps_what_was_mapped() {
    let trial = trial([finished(json!({"result": "no", "pr": 5}))]).await;
    let node = trial.node(json!({"output_mapping": {"pr": "number"}, "success_criteria": {"required": ["url"]}}));
    let outcome = node.run(context(json!({}))).await.unwrap();
    let NodeOutcome::Failed { update, error } = outcome else { panic!("{outcome:?}") };
    assert!(error.contains("url"), "{error}");
    assert_eq!(update["number"], 5);
}

#[tokio::test]
async fn transient_errors_use_the_steps_retries() {
    let offline = || Err(Error::Unavailable("machine is offline".into()));
    let trial = trial([offline(), offline()]).await;
    let node = trial.node(json!({"retry": {"max_attempts": 2}}));
    assert!(matches!(node.run(context(json!({}))).await, Err(NodeError::Transient(_))));
    let last = node.run(NodeContext { attempt: 2, ..context(json!({})) }).await.unwrap();
    assert!(matches!(last, NodeOutcome::Failed { .. }));
}

#[tokio::test]
async fn questions_suspend_and_answers_go_back_by_their_text() {
    let ask = Launched::Question {
        questions: vec!["Which?".into()],
        resume_from: json!({"agent_id": "a", "session_id": "s1"}),
    };
    let trial = trial([Ok(ask), finished(json!({"result": "ok"}))]).await;
    let node = trial.node(json!({}));
    let state = json!({"request": "go"});
    let asked = node.run(context(state.clone())).await.unwrap();
    let answers = json!({"0": "this one"}).as_object().unwrap().clone();
    let (seen, ctx) = resumed(state, asked, Resume::Answers { answers });
    assert!(seen["payload"].to_string().contains("Which?"));
    assert_eq!(seen["update"], json!({"_slack_ask_context_ts": "s"}));
    done(node.run(ctx).await);
    assert_eq!(trial.input(1)["clarification_context"], json!({"Which?": "this one"}));
    let tasks = trial.runtime.tasks.lock().unwrap();
    assert_eq!(tasks[1].resume_from.as_ref().unwrap()["session_id"], "s1");
}

#[tokio::test]
async fn questions_in_the_output_suspend_too() {
    let report = json!({"result": "?", "context_sufficient": false, "questions": ["A?", "B?"]});
    let trial = trial([finished(report), finished(json!({"result": "ok"}))]).await;
    let node = trial.node(json!({}));
    let asked = node.run(context(json!({}))).await.unwrap();
    assert!(matches!(asked, NodeOutcome::Suspend { .. }), "{asked:?}");
    // After a crash here the questions are not taken for a result.
    assert_eq!(trial.bench.records().await[0].status, TaskStatus::Limited);
}

#[tokio::test]
async fn an_unanswered_question_of_an_http_agent_suspends() {
    let trial = trial([finished(json!({"result": "guess"}))]).await;
    let asked = json!({ "state._pending_question": { "question": "Sure?", "options": null } });
    trial.bench.desk.runs.patch("r", asked.as_object().unwrap().clone()).await.unwrap();
    let outcome = trial.node(json!({})).run(context(json!({}))).await.unwrap();
    let (seen, _) = resumed(json!({}), outcome, Resume::QuotaAvailable);
    assert!(seen["payload"].to_string().contains("Sure?"));
    assert!(!trial.bench.state().await.contains_key("_pending_question"));
}

#[tokio::test]
async fn a_spent_runtime_parks_the_step_and_its_session() {
    let trial = trial([exhausted(), finished(json!({"result": "ok"}))]).await;
    let node = trial.node(json!({}));
    let state = json!({"request": "go"});
    let parked = node.run(context(state.clone())).await.unwrap();
    let locks = trial.queue.list().await.unwrap();
    assert_eq!((locks[0].id.as_str(), locks[0].queue.len()), ("agent:a", 1));

    // The session of the stopped attempt is on the run.
    let task_key = trial.bench.records().await[0].id.clone();
    let checkpoint =
        json!({ "state._quota_checkpoint_s": { "agent_id": "a", "task_key": task_key, "session_id": "s1" } });
    trial.bench.desk.runs.patch("r", checkpoint.as_object().unwrap().clone()).await.unwrap();

    let (seen, ctx) = resumed(state, parked, Resume::QuotaAvailable);
    assert_eq!(
        (&seen["payload"]["key"], &seen["payload"]["agent_id"], &seen["payload"]["waits"]),
        (&json!("agent:a"), &json!("a"), &json!(1))
    );
    QuotaRelease::new(trial.queue.clone(), Arc::new(Quiet)).resume_now("agent:a").await.unwrap();
    done(node.run(ctx).await);
    assert!(trial.queue.list().await.unwrap().is_empty());
    assert!(trial.input(1)["resume_note"].as_str().unwrap().starts_with("Resumed after a usage limit"));
    let tasks = trial.runtime.tasks.lock().unwrap();
    assert_eq!(tasks[1].resume_from.as_ref().unwrap()["session_id"], "s1");
}

#[tokio::test]
async fn a_locked_runtime_is_not_asked() {
    let trial = trial([exhausted()]).await;
    let node = trial.node(json!({}));
    node.run(context(json!({}))).await.unwrap();
    let other = NodeContext { run_id: "r2".into(), ..context(json!({})) };
    trial.bench.desk.runs.create(&Run::new("r2", "w", "")).await.unwrap();
    assert!(matches!(node.run(other).await.unwrap(), NodeOutcome::Suspend { .. }));
    assert_eq!(trial.launches(), 1);

    let strict = trial.node_in(json!({}), json!({"fail_on_quota": true}));
    let refused = strict.run(NodeContext { run_id: "r2".into(), ..context(json!({})) }).await.unwrap();
    let NodeOutcome::Failed { error, .. } = refused else { panic!("{refused:?}") };
    assert!(error.contains("runtime 'agent:a' is out of quota"), "{error}");
}

#[tokio::test]
async fn after_a_restart_the_step_goes_on_with_its_last_attempt() {
    let trial = trial([finished(json!({"result": "again"}))]).await;
    let node = trial.node(json!({"output_mapping": {"result": "out"}}));
    let cut_off = |task: &str| {
        let scratch = Some(json!({ "task": task }));
        NodeContext { recovered: true, scratch, ..context(json!({})) }
    };
    let record = |id: &str, status, age| AgentTaskRecord {
        id: id.into(),
        run_id: "r".into(),
        step_id: "s".into(),
        agent_id: "a".into(),
        visit: 1,
        status,
        outputs: vec![json!({"type": "final", "content": {"result": "stored"}})],
        created_at: Some(Utc::now() - chrono::TimeDelta::seconds(age)),
        ..Default::default()
    };
    // It had finished: the output counts, nothing runs again.
    trial.bench.desk.tasks.insert(&record("t1", TaskStatus::Finished, 60)).await.unwrap();
    assert_eq!(done(node.run(cut_off("t1")).await)["out"], "stored");
    assert_eq!(trial.launches(), 0);

    // It was working: the runtime gets the same task to attach to.
    trial.bench.desk.tasks.insert(&record("t2", TaskStatus::Working, 0)).await.unwrap();
    assert_eq!(done(node.run(cut_off("t2")).await)["out"], "again");
    assert_eq!(trial.runtime.tasks.lock().unwrap()[0].options["task_id"], "t2");
}

#[tokio::test]
async fn a_detached_agent_reports_later() {
    let trial = trial([Ok(Launched::Detached { agent_url: "http://a".into() })]).await;
    let node = trial.node(json!({"output_mapping": {"result": "out"}}));
    let waiting = node.run(context(json!({}))).await.unwrap();
    let output = json!({"result": "late"}).as_object().unwrap().clone();
    let (seen, ctx) = resumed(json!({}), waiting, Resume::AgentOutput { output });
    assert!(seen["payload"].to_string().contains("http://a"));
    assert!(trial.bench.grants.revoked.lock().unwrap().is_empty());
    assert_eq!(done(node.run(ctx).await)["out"], "late");
    assert_eq!(trial.bench.records().await[0].status, TaskStatus::Finished);
}

#[tokio::test]
async fn a_stopped_run_fails_nothing() {
    let trial = trial([Err(Error::Upstream("the run was stopped".into()))]).await;
    let ctx = context(json!({}));
    ctx.cancel.cancel();
    let outcome = trial.node(json!({"ignore_errors": true})).run(ctx).await;
    assert!(matches!(outcome, Err(NodeError::Fatal(_))), "{outcome:?}");
}

#[tokio::test]
async fn a_step_that_only_reads_sets_its_agent_up_like_that() {
    for only_reads in [true, false] {
        let trial = trial([finished(json!({}))]).await;
        let env_vars = json!([{"name": "GITHUB_TOKEN", "value": "t"}, {"name": "X", "value": "1"}]);
        let node = trial.node(json!({"github_read_only": only_reads, "env_vars": env_vars}));
        node.run(context(json!({}))).await.unwrap();
        let task = trial.runtime.tasks.lock().unwrap()[0].clone();
        assert_eq!(
            (task.env.len(), task.system_prompt.contains("read-only")),
            (if only_reads { 1 } else { 2 }, only_reads)
        );
    }
}

#[tokio::test]
async fn an_unknown_agent_is_named() {
    let trial = trial([]).await;
    let outcome = trial.node(json!({"agent_id": "ghost"})).run(context(json!({}))).await.unwrap();
    let NodeOutcome::Failed { error, .. } = outcome else { panic!("{outcome:?}") };
    assert!(error.starts_with("[step 's'] AgentDefinition 'ghost' not found."), "{error}");
}

#[tokio::test]
async fn reads_are_declared() {
    let trial = trial([]).await;
    let workflow: WorkflowDefinition = serde_json::from_value(json!({"id": "w", "name": "w", "steps": []})).unwrap();
    for (fields, expected) in [
        (json!({}), None),
        (json!({"user_template": "x"}), Some(vec!["project_id"])),
        (json!({"input_mapping": {"b": "c"}}), Some(vec!["b", "project_id"])),
    ] {
        let mut step = json!({ "id": "s", "type": "claude-agent", "agent_id": "a" });
        step.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        let reads = trial.step.implicit_reads(&serde_json::from_value(step).unwrap(), &workflow);
        assert_eq!(reads, expected.map(|keys| keys.into_iter().map(str::to_owned).collect::<Vec<_>>()));
    }
}

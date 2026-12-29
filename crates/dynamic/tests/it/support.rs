use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_agents::limits::LimitPolicy;
use carrier_agents::quota::{Capacity, Clock, QuotaQueue, QuotaRelease};
use carrier_core::interrupt::Decision;
use carrier_core::model::{AgentDefinition, Caller, Run, RunStatus, StepStatus, WorkflowDefinition};
use carrier_core::ports::{
    AccessPolicy, ChatAddon, ChatMessage, ChatRequest, ChatResponse, ChatRole, Llm, LlmProvider, Notifier, StartRun,
    Suspension, Usage,
};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_dynamic::outcome::JobOutcome;
use carrier_dynamic::record::{DynamicRecord, Job};
use carrier_dynamic::{Dynamic, DynamicDeps, JobAgent, JobTask, Pace, Planner};
use carrier_store::Store;
use carrier_workflow::{Compiler, RunConfig, RunDeps, RunService, StepRegistry};
use chrono::Utc;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

pub const STEP: &str = "orchestrator";

// ─── the model ──────────────────────────────────────────────────────────────

/// Answers in order; one more question than answers fails the step.
#[derive(Default)]
pub struct Model {
    answers: Mutex<VecDeque<Result<String>>>,
    pub prompts: Mutex<Vec<(String, String)>>,
    pub schemas: Mutex<Vec<Option<Value>>>,
}

impl Model {
    pub fn will(&self, answer: Value) {
        let answer = match answer {
            Value::String(text) => text,
            Value::Array(actions) => json!({ "summary": "scripted", "actions": actions }).to_string(),
            answer if answer["actions"].is_array() => answer.to_string(),
            action => json!({ "summary": "scripted", "actions": [action] }).to_string(),
        };
        self.answers.lock().unwrap().push_back(Ok(answer));
    }

    pub fn breaks(&self, error: Error) {
        self.answers.lock().unwrap().push_back(Err(error));
    }

    pub fn asked(&self) -> usize {
        self.prompts.lock().unwrap().len()
    }

    pub fn prompt(&self, number: usize) -> String {
        self.prompts.lock().unwrap()[number].1.clone()
    }
}

#[async_trait]
impl Llm for Model {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        let text = |role| {
            let found = request.messages.iter().find(|m| m.role == role);
            found.map(|m| m.content.clone()).unwrap_or_default()
        };
        self.prompts.lock().unwrap().push((text(ChatRole::System), text(ChatRole::User)));
        self.schemas.lock().unwrap().push(request.response_schema.clone());
        let answer = self.answers.lock().unwrap().pop_front();
        let content = answer.unwrap_or_else(|| Err(Error::Invalid("the model was asked more than scripted".into())))?;
        let usage = Usage { input_tokens: 10, output_tokens: 5, ..Usage::default() };
        Ok(ChatResponse { message: ChatMessage::new(ChatRole::Assistant, content), usage, model: "m".into() })
    }
}

pub struct Models(pub Arc<Model>);

impl LlmProvider for Models {
    fn get(&self, _: Option<&str>) -> Result<Arc<dyn Llm>> {
        Ok(self.0.clone())
    }

    fn names(&self) -> Vec<String> {
        vec!["m".into()]
    }
}

// ─── the agents ─────────────────────────────────────────────────────────────

/// Outcomes by job, in order; without one, a job finishes with a summary.
#[derive(Default)]
pub struct Workers {
    outcomes: Mutex<BTreeMap<String, VecDeque<JobOutcome>>>,
    /// Jobs that work until they get a permit.
    holds: Mutex<BTreeMap<String, Arc<Semaphore>>>,
    pub tasks: Mutex<Vec<JobTask>>,
    pub told: Mutex<BTreeMap<String, Vec<String>>>,
    /// Job runs whose agent was stopped, and those that ended with their status.
    pub stopped: Mutex<Vec<String>>,
    pub ended: Mutex<Vec<(String, RunStatus)>>,
}

impl Workers {
    pub fn will(&self, job: &str, outcome: JobOutcome) {
        self.outcomes.lock().unwrap().entry(job.into()).or_default().push_back(outcome);
    }

    pub fn hold(&self, job: &str) {
        self.holds.lock().unwrap().insert(job.into(), Arc::new(Semaphore::new(0)));
    }

    /// Let the held `job` end, now and from now on.
    pub fn release(&self, job: &str) {
        self.holds.lock().unwrap()[job].add_permits(1000);
    }

    /// Jobs in the order they were started.
    pub fn order(&self) -> Vec<String> {
        self.tasks.lock().unwrap().iter().map(|t| t.job_id.clone()).collect()
    }

    pub fn ran(&self, job: &str) -> usize {
        self.order().iter().filter(|j| *j == job).count()
    }

    pub fn task(&self, job: &str, attempt: u32) -> JobTask {
        let tasks = self.tasks.lock().unwrap();
        let found = tasks.iter().find(|t| t.job_id == job && t.attempt == attempt);
        found.unwrap_or_else(|| panic!("no attempt {attempt} of {job}")).clone()
    }

    pub fn input(&self, job: &str, attempt: u32) -> Value {
        json!(self.task(job, attempt).input)
    }
}

#[async_trait]
impl JobAgent for Workers {
    async fn work(&self, task: &JobTask, _: &CancellationToken) -> Option<JobOutcome> {
        self.tasks.lock().unwrap().push(task.clone());
        let hold = self.holds.lock().unwrap().get(&task.job_id).cloned();
        if let Some(hold) = hold {
            hold.acquire().await.unwrap().forget();
        }
        let next = self.outcomes.lock().unwrap().get_mut(&task.job_id).and_then(VecDeque::pop_front);
        Some(next.unwrap_or_else(|| finished(json!({ "summary": format!("{} done", task.job_id) }))))
    }

    fn tell(&self, run_id: &str, text: &str, _: bool) {
        self.told.lock().unwrap().entry(run_id.into()).or_default().push(text.into());
    }

    fn unread(&self, run_id: &str) -> Vec<String> {
        self.told.lock().unwrap().remove(run_id).unwrap_or_default()
    }

    async fn stop(&self, run_id: &str) {
        self.stopped.lock().unwrap().push(run_id.into());
    }

    async fn ended(&self, run: &Run) {
        self.ended.lock().unwrap().push((run.id.clone(), run.status));
    }
}

pub fn finished(output: Value) -> JobOutcome {
    JobOutcome::finished(output.as_object().unwrap().clone())
}

/// `output` of an agent that says what it used in the job `id`.
pub fn using(id: &str, output: Value, tokens: u64) -> JobOutcome {
    let usage = json!({"input_tokens": tokens - 1, "output_tokens": 1, "total_tokens": tokens});
    finished(with(output, json!({ format!("_agent_token_usage_{id}"): usage })))
}

pub fn failed(error: &str) -> JobOutcome {
    JobOutcome::failed(error)
}

pub fn asks(question: &str) -> JobOutcome {
    JobOutcome::asks(vec![question.into()], Some(json!({ "session": "s-1" })))
}

// ─── the plan ───────────────────────────────────────────────────────────────

pub fn job(id: &str, category: &str, agent: &str, after: &[&str]) -> Value {
    json!({
        "id": id, "category": category, "agent_id": agent, "title": id, "prompt": format!("do {id}"),
        "depends_on": after,
    })
}

pub fn code(id: &str, after: &[&str]) -> Value {
    job(id, "execution", "coder", after)
}

pub fn check(id: &str, after: &[&str]) -> Value {
    job(id, "validation", "tester", after)
}

pub fn research(id: &str, after: &[&str]) -> Value {
    job(id, "planning", "researcher", after)
}

pub fn add(jobs: &[Value]) -> Value {
    json!({ "kind": "add_jobs", "jobs": jobs })
}

pub fn finish() -> Value {
    json!({ "kind": "finish", "text": "all done" })
}

pub fn act(kind: &str, job: &str, text: &str) -> Value {
    json!({ "kind": kind, "job_id": job, "job_ids": [job], "text": text })
}

pub fn with(mut base: Value, more: Value) -> Value {
    base.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    base
}

/// The step with `more` in place of its defaults.
pub fn step(more: Value) -> Value {
    let base = json!({
        "id": STEP,
        "type": "dynamic",
        "agent_pool": [
            {"agent_id": "researcher", "max_instances": 2, "categories": ["planning"]},
            {"agent_id": "coder", "max_instances": 3, "categories": ["execution", "integration"]},
            {"agent_id": "tester", "max_instances": 2, "categories": ["validation"]},
        ],
        "datasources": [{"source_id": "crm", "operations": ["get_account"], "description": "customer accounts"}],
        "automation": "auto",
    });
    with(base, more)
}

// ─── a carrier ──────────────────────────────────────────────────────────────

struct Everybody;

impl AccessPolicy for Everybody {
    fn can_see(&self, _: &Caller, _: &WorkflowDefinition) -> bool {
        true
    }

    fn can_manage_integration(&self, _: &Caller, _: &str) -> bool {
        true
    }
}

struct NoPools;

#[async_trait]
impl Capacity for NoPools {
    async fn has_capacity(&self, _: &str) -> Result<bool> {
        Ok(false)
    }
}

/// Remembers the gates it was told about.
#[derive(Default)]
pub struct Chat {
    pub posted: Mutex<Vec<Object>>,
    names: Mutex<Vec<(u32, bool)>>,
}

#[async_trait]
impl Notifier for Chat {
    async fn questions(&self, _: Suspension<'_>, _: &ChatAddon, _: &[String]) -> Object {
        Object::new()
    }

    async fn decisions(&self, at: Suspension<'_>, addon: &ChatAddon, payload: &Object) -> Object {
        if !addon.attached() {
            return Object::new();
        }
        let mut names = self.names.lock().unwrap();
        assert!(!names.contains(&(at.visit, at.replayed)), "two gates under one name");
        names.push((at.visit, at.replayed));
        self.posted.lock().unwrap().push(payload.clone());
        Object::from_iter([("_slack_ask_context_ts".to_owned(), "1.2".into())])
    }
}

/// One carrier process.
pub struct World {
    pub store: Store,
    pub model: Arc<Model>,
    pub workers: Arc<Workers>,
    pub chat: Arc<Chat>,
    pub queue: QuotaQueue,
    pub runs: RunService,
    pub dynamic: Dynamic,
}

impl World {
    pub async fn new() -> Self {
        let world = Self::on(Store::memory(), "a");
        world.prepare().await;
        world
    }

    /// One whose limits pass by `clock`.
    pub async fn at(clock: Clock) -> Self {
        let workers = Arc::<Workers>::default();
        let world = Self::with_clock(Store::memory(), "a", workers.clone(), clock);
        let world = Self { workers, ..world };
        world.prepare().await;
        world
    }

    pub async fn prepare(&self) {
        for id in ["researcher", "coder", "tester"] {
            let agent = json!({
                "id": id, "name": id, "image": "i", "default_runtime": "docker", "description": format!("the {id}"),
            });
            let agent: AgentDefinition = serde_json::from_value(agent).unwrap();
            self.store.repository::<AgentDefinition>().put(&agent).await.unwrap();
        }
    }

    /// Another process on the same storage, with agents and model of its own.
    pub fn on(store: Store, name: &str) -> Self {
        let workers = Arc::<Workers>::default();
        Self { workers: workers.clone(), ..Self::with_agents(store, name, workers) }
    }

    /// One whose jobs are done by `agents` instead of [`Self::workers`].
    pub fn with_agents(store: Store, name: &str, agents: Arc<dyn JobAgent>) -> Self {
        Self::with_clock(store, name, agents, Arc::new(Utc::now))
    }

    fn with_clock(store: Store, name: &str, agents: Arc<dyn JobAgent>, clock: Clock) -> Self {
        let (model, chat) = (Arc::<Model>::default(), Arc::<Chat>::default());
        let queue = QuotaQueue::new(store.repository(), Arc::new(NoPools)).with_clock(clock);
        let dynamic = Dynamic::new(DynamicDeps {
            runs: store.runs(),
            tokens: store.repository(),
            agents: store.repository(),
            runners: store.repository(),
            workers: agents,
            planner: Planner { llms: Arc::new(Models(Arc::clone(&model))), provider: None, model: None },
            queue: queue.clone(),
            limits: LimitPolicy { margin_s: 0, ..LimitPolicy::default() },
            notifier: chat.clone(),
            owners: None,
            instance: name.into(),
            pace: Pace {
                look: Duration::from_millis(5),
                lease: Duration::from_millis(150),
                step: Duration::from_millis(5),
                retry: Duration::from_millis(2),
            },
        });
        let mut registry = StepRegistry::new();
        let listener = dynamic.listener();
        registry.register(Arc::new(dynamic.clone())).unwrap();
        let deps = RunDeps {
            runs: store.runs(),
            workflows: store.repository(),
            checkpoints: store.checkpointer(),
            values: store.key_values(),
            leases: store.leases(),
            compiler: Compiler::new(Arc::new(registry), None),
            outputs: None,
            access: Arc::new(Everybody),
            runtimes: Vec::new(),
            listeners: vec![listener],
        };
        let config = RunConfig { heartbeat: Duration::from_millis(20), ..RunConfig::new(name) };
        Self { runs: RunService::new(deps, config), store, model, workers: Arc::default(), chat, queue, dynamic }
    }

    /// Start a run of a workflow with this one step.
    pub async fn start(&self, more: Value) -> String {
        self.start_all(json!([step(more)]), json!({ "fail_on_quota": false })).await
    }

    pub async fn start_all(&self, steps: Value, workflow: Value) -> String {
        self.start_with(steps, workflow, Value::Null).await
    }

    /// `trigger`: what started the run.
    pub async fn start_with(&self, steps: Value, workflow: Value, trigger: Value) -> String {
        let workflow = with(json!({ "id": "wf", "steps": steps }), workflow);
        let workflow: WorkflowDefinition = serde_json::from_value(workflow).unwrap();
        self.store.repository::<WorkflowDefinition>().put(&workflow).await.unwrap();
        let request = StartRun {
            workflow_id: "wf".into(),
            user_request: "build A and B".into(),
            state: Object::from_iter([("trigger_payload".to_owned(), trigger)]),
            ..StartRun::default()
        };
        self.runs.start_as(&Caller::System, request).await.unwrap().id
    }

    /// Run the step until its run ends or waits.
    pub async fn run(&self, more: Value) -> Run {
        let id = self.start(more).await;
        self.settled(&id).await
    }

    pub async fn settled(&self, id: &str) -> Run {
        tokio::time::timeout(Duration::from_secs(20), self.runs.idle()).await.expect("the run does not settle");
        self.get(id).await
    }

    pub async fn get(&self, id: &str) -> Run {
        self.store.runs().get(id).await.unwrap().unwrap()
    }

    pub async fn decide(&self, id: &str, approved: bool, decision: Decision) -> Run {
        let caller = Caller::System;
        if approved {
            self.runs.approve(&caller, id, decision).await.unwrap();
        } else {
            self.runs.reject(&caller, id, decision).await.unwrap();
        }
        self.settled(id).await
    }

    pub async fn approve(&self, id: &str) -> Run {
        self.decide(id, true, Decision::default()).await
    }

    /// The working agent of an attempt asks, as the callback route stores it.
    pub async fn ask(&self, child: &str, question: &str) {
        let asked = json!({ "state._pending_question": { "question": question, "options": null } });
        self.store.runs().patch(child, asked.as_object().unwrap().clone()).await.unwrap();
    }

    pub async fn started(&self, job: &str, times: usize) {
        eventually(&format!("{job} runs"), || async { self.workers.ran(job) == times }).await;
    }

    pub fn releases(&self) -> QuotaRelease {
        QuotaRelease::new(self.queue.clone(), Arc::new(self.runs.clone()))
    }
}

pub fn record(run: &Run) -> DynamicRecord {
    serde_json::from_value(run.dynamic[STEP].clone()).unwrap()
}

pub fn job_of(run: &Run, id: &str) -> Job {
    record(run).job(id).unwrap_or_else(|| panic!("no job {id}")).clone()
}

pub fn reasons(run: &Run, job: &str) -> Vec<&'static str> {
    job_of(run, job).attempts.iter().map(|a| a.reason.name()).collect()
}

/// What the step gave to the workflow.
pub fn result(run: &Run) -> &Value {
    &run.state[STEP]
}

pub fn completed(run: &Run) {
    let record = record(run);
    assert_eq!((run.status, record.error), (RunStatus::Completed, None), "{:?}", run.state.get("error"));
    assert_eq!(run.step_statuses[STEP], StepStatus::Finished);
    assert_eq!(result(run)["status"], "completed");
}

/// Wait for something another task does.
pub async fn eventually<F: std::future::Future<Output = bool>>(what: &str, mut check: impl FnMut() -> F) {
    for _ in 0..2000 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting until {what}");
}

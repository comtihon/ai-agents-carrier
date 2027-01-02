use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::concurrency::SlotTiming;
use carrier_core::interrupt::{Resume, Waiting};
use carrier_core::model::{Caller, Permission, Run, RunStatus, RuntimeKind, Subject, WorkflowDefinition};
use carrier_core::ports::{
    AccessPolicy, AgentRuntime, AgentTask, Launched, Repository, RunListener, RunStore, StartRun,
};
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_steps::triggers::CRON;
use carrier_store::memory::MemoryBlobStore;
use carrier_store::MemoryStore;
use carrier_workflow::outputs::{OutputLimits, StepOutputs};
use carrier_workflow::{Compiler, RunConfig, RunDeps, RunService, StepRegistry};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// What the scripted steps did, and how to hold them up.
pub struct Script {
    pub log: Mutex<Vec<(String, Object)>>,
    /// Steps with `block: true` take one permit each.
    pub gate: Semaphore,
    /// What a step leaks, by its id: into its output, and into its error.
    pub secrets: Mutex<BTreeMap<String, String>>,
}

impl Script {
    pub fn visits(&self) -> BTreeMap<String, usize> {
        let mut visits = BTreeMap::new();
        for (step, _) in self.log.lock().unwrap().iter() {
            *visits.entry(step.clone()).or_default() += 1;
        }
        visits
    }

    pub fn count(&self, step: &str) -> usize {
        self.visits().get(step).copied().unwrap_or_default()
    }

    /// The state `step` last saw.
    pub fn seen(&self, step: &str) -> Object {
        let log = self.log.lock().unwrap();
        log.iter().rev().find(|(id, _)| id == step).map(|(_, state)| state.clone()).unwrap()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Behaviour {
    /// Writes `set` and, for `fill`, texts of the given lengths; fails with `fail`, `record_fail` or `soft_fail`;
    /// waits with `block`.
    Work,
    Approval,
    Questions,
    Agent,
    /// Looks `looks` times, `pause_ms` apart; writes how often it looked.
    Poll,
}

struct Scripted {
    name: &'static str,
    behaviour: Behaviour,
    traits: Traits,
    integration: Option<&'static str>,
    script: Arc<Script>,
}

impl StepType for Scripted {
    fn info(&self) -> StepTypeInfo {
        let trigger = self.traits.trigger;
        StepTypeInfo { name: self.name, label: self.name, integration: self.integration, trigger }
    }

    fn traits(&self) -> Traits {
        self.traits
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        if step.config.contains_key("broken") {
            return Err(Error::Invalid(format!("step '{}' is broken", step.id)));
        }
        let script = Arc::clone(&self.script);
        Ok(Arc::new(ScriptedNode { step: step.clone(), behaviour: self.behaviour, script }))
    }

    fn inline_script(&self, step: &Step) -> Option<String> {
        step.config.get("code").and_then(Value::as_str).map(str::to_owned)
    }

    fn admin_only(&self, step: &Step) -> Option<String> {
        step.config.contains_key("dangerous").then(|| format!("step '{}' needs an administrator", step.id))
    }
}

struct ScriptedNode {
    step: Step,
    behaviour: Behaviour,
    script: Arc<Script>,
}

impl ScriptedNode {
    fn text(&self, field: &str) -> Option<String> {
        self.step.config.get(field).and_then(Value::as_str).map(str::to_owned)
    }

    fn poll(&self, ctx: &NodeContext) -> NodeOutcome {
        let number = |field: &str| self.step.config.get(field).and_then(Value::as_u64).unwrap_or(1);
        let looks = ctx.scratch.as_ref().and_then(Value::as_u64).unwrap_or_default() + 1;
        let mut update = Object::from_iter([(self.step.id.clone(), json!(looks))]);
        if looks == 1 {
            update.insert(format!("{}_began", self.step.id), true.into());
        }
        if looks == number("looks") {
            return NodeOutcome::Done(update);
        }
        NodeOutcome::Again { after: Duration::from_millis(number("pause_ms")), update, scratch: json!(looks) }
    }

    async fn work(&self, ctx: &NodeContext) -> Result<NodeOutcome, NodeError> {
        if self.step.config.contains_key("block") {
            self.script.gate.acquire().await.unwrap().forget();
        }
        if let Some(reason) = self.text("cancel_run") {
            return Err(NodeError::CancelRun(reason));
        }
        let failing = self.step.config.get("fail_visits").and_then(Value::as_u64).unwrap_or(u64::MAX);
        let runs = self.script.count(&self.step.id) as u64;
        let mut update = self.step.config.get("set").and_then(Value::as_object).cloned().unwrap_or_default();
        for (key, length) in self.step.config.get("fill").and_then(Value::as_object).into_iter().flatten() {
            update.insert(key.clone(), "z".repeat(length.as_u64().unwrap() as usize).into());
        }
        if let Some(key) = self.text("count") {
            let count = ctx.state.get(&key).and_then(Value::as_u64).unwrap_or_default() + 1;
            update.insert(key, json!(count));
        }
        let secret = self.script.secrets.lock().unwrap().get(&self.step.id).cloned().unwrap_or_default();
        if !secret.is_empty() {
            update.insert("leak".into(), secret.clone().into());
        }
        if runs <= failing {
            if let Some(error) = self.text("fail").map(|error| error + &secret) {
                return Err(NodeError::Fatal(error));
            }
            if let Some(error) = self.text("record_fail") {
                return Ok(NodeOutcome::Failed { update, error });
            }
            if let Some(error) = self.text("soft_fail") {
                return Ok(NodeOutcome::SoftFailed { update, error });
            }
        }
        Ok(NodeOutcome::Done(update))
    }
}

#[async_trait]
impl Node for ScriptedNode {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        self.script.log.lock().unwrap().push((self.step.id.clone(), (*ctx.state).clone()));
        let key = self.step.output_key_or_id().to_owned();
        match (self.behaviour, Resume::of(&ctx)?) {
            (Behaviour::Work, _) => self.work(&ctx).await,
            (Behaviour::Poll, _) => Ok(self.poll(&ctx)),
            (Behaviour::Approval, Some(Resume::Decision(decision))) => {
                let mut update = decision.corrections;
                update.insert(key, decision.approved.into());
                update.insert("reject_reason".into(), json!(decision.reason));
                Ok(NodeOutcome::Done(update))
            }
            (Behaviour::Approval, _) => {
                let payload = Object::from_iter([("plan".to_owned(), json!("the plan"))]);
                let rejection_continues = self.step.config.contains_key("replans");
                Ok(Waiting::Approval { payload, rejection_continues }.suspend())
            }
            (Behaviour::Questions, Some(Resume::Answers { answers })) => Ok(NodeOutcome::set(key, answers)),
            (Behaviour::Questions, _) => Ok(Waiting::Questions(vec!["Which repo?".into()]).suspend()),
            (Behaviour::Agent, Some(Resume::AgentOutput { output })) => Ok(NodeOutcome::set(key, output)),
            (Behaviour::Agent, _) => Ok(Waiting::Agent { agent_url: format!("http://{}", self.step.id) }.suspend()),
        }
    }
}

pub fn registry(script: &Arc<Script>) -> StepRegistry {
    let mut registry = StepRegistry::new();
    let mut add = |name, behaviour, traits, integration| {
        let script = Arc::clone(script);
        registry.register(Arc::new(Scripted { name, behaviour, traits, integration, script })).unwrap();
    };
    let plain = Traits::default();
    let waits = Traits { multi_route: true, uncounted: true, ..plain };
    add("work", Behaviour::Work, plain, None);
    add("script", Behaviour::Work, Traits { reads_all_state: true, ..plain }, None);
    add("notify", Behaviour::Work, Traits { on_finish: true, ..plain }, None);
    add("github", Behaviour::Work, Traits { on_finish: true, ..plain }, Some("github"));
    add("brain", Behaviour::Work, plain, Some("brain"));
    add("human_approval", Behaviour::Approval, waits, None);
    add("ask_context", Behaviour::Questions, waits, None);
    add("agent", Behaviour::Agent, waits, None);
    add("poll", Behaviour::Poll, Traits { on_finish: true, ..plain }, None);
    registry.register(Arc::new(CRON)).unwrap();
    registry
}

/// Everybody sees public workflows; those of an integration, super admins.
pub struct TestAccess;

impl AccessPolicy for TestAccess {
    fn can_see(&self, caller: &Caller, workflow: &WorkflowDefinition) -> bool {
        let owner = workflow.ownership.owner_id.as_deref();
        let own = owner.is_none() || caller.subject().map(|s| s.id.as_str()) == owner;
        let managed = workflow.integration.as_deref();
        *caller == Caller::System || (own && managed.is_none_or(|i| self.can_manage_integration(caller, i)))
    }

    fn can_manage_integration(&self, caller: &Caller, _: &str) -> bool {
        *caller == Caller::System || caller.subject().is_some_and(|s| s.is_super_admin)
    }
}

#[derive(Default)]
pub struct FakeRuntime {
    pub alive: Mutex<BTreeSet<String>>,
    pub cleaned: Mutex<Vec<String>>,
}

#[async_trait]
impl AgentRuntime for FakeRuntime {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Docker
    }

    async fn launch(&self, _: AgentTask, _: CancellationToken) -> Result<Launched> {
        Err(Error::Unavailable("not in tests".into()))
    }

    async fn is_alive(&self, agent_url: &str) -> bool {
        self.alive.lock().unwrap().contains(agent_url)
    }

    async fn cleanup(&self, run_id: &str) -> Result<()> {
        self.cleaned.lock().unwrap().push(run_id.to_owned());
        Ok(())
    }
}

/// Remembers how runs ended; always fails, which must not matter.
#[derive(Default)]
pub struct FakeListener {
    pub ended: Mutex<Vec<(String, RunStatus)>>,
    /// With how many directories on machines each run still had.
    pub deleted: Mutex<Vec<(String, usize)>>,
}

#[async_trait]
impl RunListener for FakeListener {
    async fn ended(&self, run: &Run) -> Result<()> {
        self.ended.lock().unwrap().push((run.id.clone(), run.status));
        Err(Error::Unavailable("the listener is broken".into()))
    }

    async fn deleted(&self, run: &Run) -> Result<()> {
        self.deleted.lock().unwrap().push((run.id.clone(), run.runner_workspaces.len()));
        Err(Error::Unavailable("the listener is broken".into()))
    }
}

/// One replica. [`World::peer`] makes another on the same storage.
pub struct World {
    pub store: MemoryStore,
    pub blobs: MemoryBlobStore,
    pub script: Arc<Script>,
    pub compiler: Compiler,
    pub runs: RunService,
    pub runtime: Arc<FakeRuntime>,
    pub listener: Arc<FakeListener>,
}

impl World {
    pub fn new() -> Self {
        Self::on(MemoryStore::new(), MemoryBlobStore::default(), "a", 3)
    }

    pub fn peer(&self, name: &str) -> Self {
        Self::on(self.store.clone(), self.blobs.clone(), name, 3)
    }

    pub fn on(store: MemoryStore, blobs: MemoryBlobStore, name: &str, max_recoveries: u32) -> Self {
        let script = Arc::new(Script { log: Mutex::default(), gate: Semaphore::new(0), secrets: Mutex::default() });
        let outputs = Arc::new(StepOutputs::new(Arc::new(blobs.clone()), OutputLimits::default()));
        let compiler = Compiler::new(Arc::new(registry(&script)), Some(Arc::clone(&outputs)));
        Self::build(store, blobs, name, max_recoveries, script, compiler, outputs)
    }

    /// The same storage, keeping step outputs in state by other limits.
    pub fn with_limits(self, limits: OutputLimits) -> Self {
        let outputs = Arc::new(StepOutputs::new(Arc::new(self.blobs.clone()), limits));
        let compiler = Compiler::new(Arc::new(registry(&self.script)), Some(Arc::clone(&outputs)));
        Self::build(self.store, self.blobs, "a", 3, self.script, compiler, outputs)
    }

    /// The same storage, compiling with other step types.
    pub fn with_compiler(self, compiler: Compiler) -> Self {
        let outputs = Arc::new(StepOutputs::new(Arc::new(self.blobs.clone()), OutputLimits::default()));
        Self::build(self.store, self.blobs, "a", 3, self.script, compiler, outputs)
    }

    fn build(
        store: MemoryStore,
        blobs: MemoryBlobStore,
        name: &str,
        max_recoveries: u32,
        script: Arc<Script>,
        compiler: Compiler,
        outputs: Arc<StepOutputs>,
    ) -> Self {
        let (runtime, listener) = (Arc::<FakeRuntime>::default(), Arc::<FakeListener>::default());
        let deps = RunDeps {
            runs: Arc::new(store.runs()),
            workflows: Arc::new(store.repository::<WorkflowDefinition>()),
            checkpoints: store.checkpointer(),
            values: Arc::new(store.key_values()),
            leases: Arc::new(store.leases()),
            compiler: compiler.clone(),
            outputs: Some(outputs),
            access: Arc::new(TestAccess),
            runtimes: vec![runtime.clone()],
            listeners: vec![listener.clone()],
        };
        let heartbeat = Duration::from_millis(20);
        let slots = SlotTiming { poll: Duration::from_millis(5), ..SlotTiming::default() };
        let config = RunConfig { heartbeat, max_recoveries, slots, ..RunConfig::new(name) };
        Self { runs: RunService::new(deps, config), store, blobs, script, runtime, listener, compiler }
    }

    pub async fn save(&self, definition: Value) -> WorkflowDefinition {
        let workflow = workflow(definition);
        self.store.repository::<WorkflowDefinition>().put(&workflow).await.unwrap();
        workflow
    }

    /// Save a workflow `wf` with these steps and start it.
    pub async fn start(&self, steps: Value) -> String {
        self.save(json!({ "id": "wf", "steps": steps })).await;
        self.start_saved("wf").await
    }

    pub async fn start_saved(&self, id: &str) -> String {
        let request = StartRun { workflow_id: id.into(), user_request: "go".into(), ..StartRun::default() };
        self.runs.start_as(&Caller::System, request).await.unwrap().id
    }

    /// Run `steps` until the run ends or pauses.
    pub async fn run(&self, steps: Value) -> Run {
        let id = self.start(steps).await;
        self.settled(&id).await
    }

    pub async fn settled(&self, id: &str) -> Run {
        self.runs.idle().await;
        self.get(id).await
    }

    pub async fn get(&self, id: &str) -> Run {
        self.store.runs().get(id).await.unwrap().unwrap()
    }

    /// Put a run into storage as another version of carrier left it.
    pub async fn store_run(&self, run: &Run) {
        self.store.runs().create(run).await.unwrap();
    }
}

pub fn workflow(definition: Value) -> WorkflowDefinition {
    serde_json::from_value(definition).unwrap()
}

pub fn steps(steps: Value) -> Vec<Step> {
    serde_json::from_value(steps).unwrap()
}

pub fn user(id: &str, permissions: &[Permission]) -> Caller {
    let subject = Subject {
        id: id.into(),
        name: Some(id.to_uppercase()),
        email: None,
        is_super_admin: permissions.contains(&Permission::SuperAdmin),
        approvals: Default::default(),
        team: None,
        roles: BTreeSet::new(),
    };
    Caller::User { subject, permissions: permissions.iter().copied().collect() }
}

/// Wait for something another task does; fails after two seconds.
pub async fn eventually<F: std::future::Future<Output = bool>>(what: &str, mut check: impl FnMut() -> F) {
    for _ in 0..400 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting until {what}");
}

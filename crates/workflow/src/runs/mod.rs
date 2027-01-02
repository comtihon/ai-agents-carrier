//! Runs: starting, controlling, executing and recovering them.
//!
//! One replica executes a run at a time, holding a lease with an epoch; all
//! writes are fenced on it. A paused run is held by nobody. Whatever continues
//! it (a decision, an agent's callback) may arrive at any replica.

mod admission;
mod children;
mod control;
mod deferred;
mod disposal;
mod document;
mod drive;
mod housekeeping;
mod mailbox;
mod recovery;
mod resume;
mod seed;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::concurrency::SlotTiming;
use carrier_core::interrupt::Waiting;
use carrier_core::model::{Caller, Permission, Run, RunStatus, WorkflowDefinition};
use carrier_core::ports::{
    AccessPolicy, AgentChoice, AgentRuntime, KeyValueStore, LeaseStore, Repository, RunListener, RunStarter, RunStore,
    StartRun,
};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Checkpointer, Command, RunHandle};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use admission::Turn;
pub use deferred::DeferredRuns;
pub use housekeeping::{OrphanJobs, WaitingAgents};
use mailbox::Mailbox;
pub use resume::OpenDecision;

use crate::compile::Compiler;
use crate::outputs::StepOutputs;

/// What the run service works with.
pub struct RunDeps {
    pub runs: Arc<dyn RunStore>,
    pub workflows: Arc<dyn Repository<WorkflowDefinition>>,
    pub checkpoints: Arc<dyn Checkpointer>,
    pub values: Arc<dyn KeyValueStore>,
    /// The slots of workflows with a concurrency limit.
    pub leases: Arc<dyn LeaseStore>,
    pub compiler: Compiler,
    /// The store the compiler was built with.
    pub outputs: Option<Arc<StepOutputs>>,
    pub access: Arc<dyn AccessPolicy>,
    pub runtimes: Vec<Arc<dyn AgentRuntime>>,
    pub listeners: Vec<Arc<dyn RunListener>>,
}

#[derive(Debug, Clone)]
pub struct RunConfig {
    /// Unique per process start: `host:pid:nonce`. A restarted process is a
    /// new owner, so it cannot mistake its predecessor's leases for its own.
    pub instance_id: String,
    pub lease_ttl: Duration,
    /// How often leases are renewed and values left by other replicas fetched.
    pub heartbeat: Duration,
    /// How often runs of dead replicas are looked for.
    pub takeover_interval: Duration,
    /// Give a run up after this many recoveries without a step completing, and
    /// disable its workflow; 0 = never.
    pub max_recoveries: u32,
    /// For the slots of workflows with a concurrency limit.
    pub slots: SlotTiming,
}

impl RunConfig {
    pub fn new(instance_id: impl Into<String>) -> Self {
        Self {
            instance_id: instance_id.into(),
            lease_ttl: Duration::from_secs(60),
            heartbeat: Duration::from_secs(15),
            takeover_interval: Duration::from_secs(15),
            max_recoveries: 3,
            slots: SlotTiming::default(),
        }
    }
}

/// A run executing in this process.
#[derive(Clone)]
struct Active {
    handle: RunHandle,
    epoch: u64,
    /// Its turn has not come: nothing takes values yet.
    queued: bool,
    /// Someone else has the run now: stop at once, write nothing.
    lost: CancellationToken,
}

struct Inner {
    deps: RunDeps,
    config: RunConfig,
    mailbox: Mailbox,
    active: Mutex<HashMap<String, Active>>,
    tasks: TaskTracker,
    /// Set on shutdown: runs are handed over and none are started.
    closing: CancellationToken,
}

/// The use cases around runs. Cheap to clone.
#[derive(Clone)]
pub struct RunService(Arc<Inner>);

impl RunService {
    pub fn new(deps: RunDeps, config: RunConfig) -> Self {
        let mailbox = Mailbox::new(Arc::clone(&deps.values));
        Self(Arc::new(Inner {
            deps,
            config,
            mailbox,
            active: Mutex::default(),
            tasks: TaskTracker::new(),
            closing: CancellationToken::new(),
        }))
    }

    fn deps(&self) -> &RunDeps {
        &self.0.deps
    }

    fn active(&self) -> MutexGuard<'_, HashMap<String, Active>> {
        self.0.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn local(&self, run_id: &str) -> Option<Active> {
        self.active().get(run_id).cloned()
    }

    /// Wait until no run executes here any more. For tests and shutdown.
    pub async fn idle(&self) {
        self.0.tasks.close();
        self.0.tasks.wait().await;
        self.0.tasks.reopen();
    }

    // ── starting ────────────────────────────────────────────────────────

    /// Start a run for a user, who must see the workflow.
    pub async fn start_as(&self, caller: &Caller, mut request: StartRun) -> Result<Run> {
        caller.require(Permission::Write)?;
        let workflow = self.workflow(&request.workflow_id).await?;
        if !self.deps().access.can_see(caller, &workflow) {
            return Err(unknown_workflow(&request.workflow_id));
        }
        if workflow.is_chat_work() {
            // That has steps and limits of its own: see `start_saved`.
            return Err(Error::Forbidden("this workflow only has the runs of work started in the chat".into()));
        }
        request.started_by = caller.subject().map(|subject| subject.id.clone()).filter(|id| !id.is_empty());
        self.start_run(workflow, request).await
    }

    /// [`Self::start_as`] with exactly this definition, which the caller just
    /// saved: whatever that checks holds for it. Another save meanwhile does not
    /// change the run.
    pub async fn start_saved(
        &self,
        caller: &Caller,
        workflow: WorkflowDefinition,
        mut request: StartRun,
    ) -> Result<Run> {
        caller.require(Permission::Write)?;
        request.started_by = caller.subject().map(|subject| subject.id.clone()).filter(|id| !id.is_empty());
        self.start_run(workflow, request).await
    }

    async fn workflow(&self, id: &str) -> Result<WorkflowDefinition> {
        self.deps().workflows.get(id).await?.ok_or_else(|| unknown_workflow(id))
    }

    /// The workflow `id` for a trigger or another workflow. Nobody is asked there
    /// whether they see it, so for them what people start in the chat does not
    /// exist.
    async fn startable(&self, id: &str) -> Result<WorkflowDefinition> {
        let workflow = self.workflow(id).await?;
        if workflow.is_chat_work() {
            return Err(unknown_workflow(id));
        }
        Ok(workflow)
    }

    async fn start_run(&self, mut workflow: WorkflowDefinition, request: StartRun) -> Result<Run> {
        if let Some(id) = &request.run_id {
            if let Some(started) = self.deps().runs.get(id).await? {
                return Ok(started);
            }
        }
        ensure_enabled(&workflow)?;
        if self.0.closing.is_cancelled() {
            return Err(Error::Unavailable("this carrier instance is shutting down; try again".into()));
        }
        if let Some(choice) = &request.agent {
            choose_agent(&mut workflow, choice);
        }
        // A definition that does not compile fails here, before a run exists.
        self.deps().compiler.compile(&workflow)?;
        let id = request.run_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let mut run = Run::new(id, &workflow.id, &request.user_request);
        run.state = request.state;
        run.state.insert("request".into(), request.user_request.into());
        run.step_statuses = document::pending(&workflow.steps);
        run.workflow_definition = Some(json!(workflow));
        run.parent_run_id = request.parent_run_id;
        run.started_by = request.started_by;
        run.trigger_message_id = request.trigger_message_id;
        run.pr_head_dedup_key = request.pr_head_dedup_key;
        self.deps().runs.create(&run).await?;
        // Dying before the claim leaves a run nobody owns; the takeover sweep
        // of a peer starts it.
        if let Some(claimed) = self.claim(&run.id, false).await? {
            let command = Command::Start(claimed.state.clone());
            let turn = Turn::Queue { since: claimed.created_at };
            self.launch(claimed.clone(), workflow, command, turn);
            return Ok(claimed);
        }
        Ok(run)
    }

    async fn claim(&self, run_id: &str, force: bool) -> Result<Option<Run>> {
        let RunConfig { instance_id, lease_ttl, .. } = &self.0.config;
        self.deps().runs.claim(run_id, instance_id, *lease_ttl, force).await
    }

    // ── looking runs up ─────────────────────────────────────────────────

    /// A run as `caller` may see it. Runs of a workflow they cannot see do not
    /// exist for them; those of a deleted workflow are visible.
    pub async fn get(&self, caller: &Caller, run_id: &str) -> Result<Run> {
        let run = self.deps().runs.get(run_id).await?.ok_or_else(unknown_run)?;
        if let Some(workflow) = self.deps().workflows.get(&run.graph_id).await? {
            if !self.deps().access.can_see(caller, &workflow) {
                return Err(unknown_run());
            }
        }
        Ok(run)
    }

    /// The definition the run was started with.
    async fn definition_of(&self, run: &Run) -> Result<Option<WorkflowDefinition>> {
        let snapshot = run.workflow_definition.clone().filter(|d| !d.is_null());
        match snapshot {
            Some(mut snapshot) => {
                // Older snapshots hold only the steps.
                if let Some(fields) = snapshot.as_object_mut() {
                    fields.entry("id").or_insert_with(|| run.graph_id.clone().into());
                    fields.retain(|_, value| *value != Value::Null);
                }
                let broken = |e| Error::Internal(format!("run '{}': stored definition is unreadable: {e}", run.id));
                serde_json::from_value(snapshot).map(Some).map_err(broken)
            }
            None => self.deps().workflows.get(&run.graph_id).await,
        }
    }
}

#[async_trait]
impl RunStarter for RunService {
    async fn start(&self, request: StartRun) -> Result<String> {
        let workflow = self.startable(&request.workflow_id).await?;
        self.start_run(workflow, request).await.map(|run| run.id)
    }

    async fn check(&self, workflow_id: &str) -> Result<()> {
        ensure_enabled(&self.startable(workflow_id).await?)
    }

    async fn card(&self, run_id: &str) -> Result<Option<Object>> {
        let Some(run) = self.deps().runs.get(run_id).await? else { return Ok(None) };
        let waiting = self.waiting(&run).await?;
        Ok(waiting.into_iter().find_map(|(_, waiting)| match waiting {
            Waiting::Approval { payload, .. } => Some(payload),
            _ => None,
        }))
    }

    async fn withdraw(&self, run_id: &str, reason: &str) -> Result<bool> {
        self.cancel_waiting(run_id, reason).await
    }
}

/// Let `choice` do the work of every step that names an agent. The run keeps
/// this definition, so resuming it does not go back to the stored one.
fn choose_agent(workflow: &mut WorkflowDefinition, choice: &AgentChoice) {
    for step in workflow.steps.iter_mut().filter(|step| step.config.contains_key("agent_id")) {
        for (field, value) in [("agent_id", &choice.agent_id), ("model", &choice.model)] {
            if let Some(value) = value {
                step.config.insert(field.into(), value.clone().into());
            }
        }
    }
}

fn unknown_workflow(id: &str) -> Error {
    Error::NotFound(format!("Workflow '{id}' not found"))
}

fn unknown_run() -> Error {
    Error::NotFound("Run not found".into())
}

/// A disabled workflow starts no runs, whoever asks; the only check for it.
fn ensure_enabled(workflow: &WorkflowDefinition) -> Result<()> {
    if workflow.enabled {
        return Ok(());
    }
    let WorkflowDefinition { id, name, .. } = workflow;
    let label = if name.is_empty() || name == id { id.clone() } else { format!("{id} ({name})") };
    Err(Error::Conflict(format!(
        "Workflow '{label}' is disabled and cannot be started. Enable it before starting a run."
    )))
}

/// `waiting_approval`, as clients know it.
fn label(status: RunStatus) -> String {
    json!(status).as_str().unwrap_or_default().to_owned()
}

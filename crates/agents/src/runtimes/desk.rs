use std::sync::Arc;

use carrier_core::ports::{AgentTask, KeyValueStore, PublishSpec, Repository, RunStore, UsageLog, WorkspaceArchives};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::mask::masker;
use carrier_steps::TopicPublisher;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::Volume;
use crate::acp::granted::MachineAccess;
use crate::acp::prompt::Checkpoint;
use crate::concurrency::{Entry, Slot, Slots};
use crate::images::ImageRef;
use crate::inbox::Inbox;
use crate::limits::LimitPolicy;
use crate::model::{edit, AgentTaskRecord, Runner};
use crate::outcome::Judge;
use crate::ports::{Binding, GrantScope, Grants};
use crate::progress::Notes;
use crate::setup::{AgentSetup, Audience, Issued};

/// A message to send when the agent starts working, with the state it renders
/// against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OnStart {
    pub spec: PublishSpec,
    pub state: Object,
}

/// What the agent step tells carrier's own runtimes beyond [`AgentTask`];
/// travels in [`AgentTask::options`]. Holds credentials: never store or log it.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LaunchOptions {
    /// Id of the [`AgentTaskRecord`], which exists already.
    pub task_id: String,
    pub workflow_id: String,
    pub team_id: Option<String>,
    pub setup: AgentSetup,
    pub input: Object,
    /// Fields the answer must have.
    pub expected: Vec<String>,
    /// The workflow may ask the meta-LLM.
    pub use_meta_llm: bool,
    /// This execution takes over from one that was cut off.
    pub recovered: bool,
    /// When the step first waited for its runtime.
    pub since: Option<DateTime<Utc>>,
    pub on_start: Option<OnStart>,
    pub volume: Option<Volume>,
    pub health_timeout: Option<u64>,
    /// Shown to the agent with the task.
    pub images: Vec<ImageRef>,
}

impl LaunchOptions {
    pub fn into_options(self) -> Object {
        match json!(self) {
            Value::Object(options) => options,
            _ => Object::new(),
        }
    }
}

/// What every runtime of this crate works with.
#[derive(Clone)]
pub struct Desk {
    pub runs: Arc<dyn RunStore>,
    pub tasks: Arc<dyn Repository<AgentTaskRecord>>,
    pub slots: Slots,
    pub grants: Arc<dyn Grants>,
    pub archives: Arc<dyn WorkspaceArchives>,
    pub publisher: TopicPublisher,
    pub inbox: Inbox,
    pub limits: LimitPolicy,
    pub machine_access: MachineAccess,
    pub judge: Judge,
    /// Pictures for agents, and the models agents said they offer.
    pub values: Arc<dyn KeyValueStore>,
    /// Told what every attempt of an agent used.
    pub usage: Arc<dyn UsageLog>,
}

/// One task on its way through a runtime.
pub(crate) struct Assignment {
    pub task: AgentTask,
    pub options: LaunchOptions,
    pub notes: Notes,
    pub checkpoint: Option<Checkpoint>,
}

impl Assignment {
    pub fn error(&self, message: impl std::fmt::Display) -> Error {
        Error::Upstream(format!("[step '{}'] {message}", self.task.step_id))
    }

    pub fn input(&self, key: &str) -> Option<&Value> {
        self.task.agent.agent_input.get(key).filter(|v| carrier_expr::truthy(v))
    }
}

impl Desk {
    pub(crate) fn assignment(&self, mut task: AgentTask) -> Result<Assignment> {
        let options = Value::Object(std::mem::take(&mut task.options));
        let options: LaunchOptions = serde_json::from_value(options)
            .map_err(|e| Error::Internal(format!("[step '{}'] unreadable launch options: {e}", task.step_id)))?;
        let checkpoint = task.resume_from.take().and_then(|c| serde_json::from_value(c).ok());
        let notes = Notes::new(Arc::clone(&self.runs), &task.run_id, &task.step_id);
        Ok(Assignment { task, options, notes, checkpoint })
    }

    pub(crate) async fn slot(&self, job: &Assignment, runner: Option<&Runner>) -> Result<Slot> {
        // Its place in the queue must not change from one look to the next.
        let since = match job.options.since {
            Some(since) => since,
            None => self.record(job).await?.created_at.unwrap_or_else(Utc::now),
        };
        let entry = Entry {
            id: job.options.task_id.clone(),
            run_id: job.task.run_id.clone(),
            step_id: job.task.step_id.clone(),
            agent_id: job.task.agent.id.clone(),
            workflow_id: job.options.workflow_id.clone(),
        };
        self.slots.slot(&job.task.agent, runner, entry, since).await
    }

    pub(crate) async fn record(&self, job: &Assignment) -> Result<AgentTaskRecord> {
        let id = &job.options.task_id;
        self.tasks.get(id).await?.ok_or_else(|| Error::not_found("agent task", id))
    }

    pub(crate) async fn records_of(&self, run_id: &str) -> Result<Vec<AgentTaskRecord>> {
        self.tasks.find(Object::from_iter([("run_id".to_owned(), run_id.into())])).await
    }

    pub(crate) async fn update(
        &self,
        job: &Assignment,
        change: impl Fn(&mut AgentTaskRecord) + Send + Sync,
    ) -> Result<()> {
        let apply = |record: &mut AgentTaskRecord| {
            change(record);
            // Agents repeat what they were given; people read these.
            record.outputs =
                std::mem::take(&mut record.outputs).into_iter().map(|output| masker().mask_known(output)).collect();
            record.updated_at = Some(Utc::now());
            true
        };
        edit(&*self.tasks, &job.options.task_id, apply).await.map(drop)
    }

    /// The agent has its runtime and starts now: send the step's
    /// `on_start_publish`, once per task. Failing to send does not stop it.
    pub(crate) async fn announce(&self, job: &Assignment) -> Result<()> {
        let Some(message) = &job.options.on_start else { return Ok(()) };
        if self.record(job).await?.announced {
            return Ok(());
        }
        self.update(job, |record| record.announced = true).await?;
        if let Err(error) = self.publisher.publish(&message.spec, &message.state).await {
            let (run, step) = (&job.task.run_id, &job.task.step_id);
            tracing::warn!(run, step, %error, "on_start_publish failed");
        }
        Ok(())
    }

    pub(crate) fn scope(job: &Assignment, binding: Binding) -> GrantScope {
        GrantScope {
            run_id: job.task.run_id.clone(),
            step_id: job.task.step_id.clone(),
            scope: job.options.task_id.clone(),
            agent_id: job.task.agent.id.clone(),
            workflow_id: job.options.workflow_id.clone(),
            team_id: job.options.team_id.clone(),
            binding,
        }
    }

    /// The configuration for an agent that reaches carrier at `base_url`.
    /// Refused when it would lack a server the agent cannot work without.
    pub(crate) async fn issue(&self, job: &Assignment, binding: Binding, base_url: &str) -> Result<Issued> {
        let audience = Audience { scope: Self::scope(job, binding), base_url: base_url.to_owned() };
        let issued = job.options.setup.issue(&*self.grants, &audience).await;
        job.options.setup.check_issued(&issued)?;
        Ok(issued)
    }
}

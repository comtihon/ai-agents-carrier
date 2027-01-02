use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{Object, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    WaitingApproval,
    WaitingAgent,
    WaitingQuota,
    Completed,
    Failed,
    Cancelled,
    Rejected,
}

impl RunStatus {
    pub const INCOMPLETE: [Self; 4] = [Self::Running, Self::WaitingApproval, Self::WaitingAgent, Self::WaitingQuota];

    pub fn is_terminal(self) -> bool {
        !Self::INCOMPLETE.contains(&self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    Finished,
    Skipped,
    Failed,
    WaitingClarification,
    WaitingApproval,
    WaitingQuota,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOutcome {
    Succeeded,
    /// Succeeded too, but steps failed whose failure is ignored.
    CompletedWithErrors,
    Failed,
    Cancelled,
    Rejected,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    #[default]
    Workflow,
    /// One attempt of a dynamic-workflow job; hidden from the run list.
    Job,
}

/// A route's delay in progress.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitingTransition {
    pub source: String,
    pub target: String,
    pub wait_seconds: f64,
    pub started_at: DateTime<Utc>,
}

/// The run is parked in a runtime's quota queue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunPause {
    pub reason: String,
    pub step_id: String,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub job_ids: Vec<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub resets_at: Option<DateTime<Utc>>,
    pub resume_at: DateTime<Utc>,
    pub since: DateTime<Utc>,
    #[serde(default)]
    pub waits: u32,
}

/// A directory on a runner's machine used by one step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunnerWorkspace {
    pub step_id: String,
    pub runner_id: String,
    pub dir: String,
    #[serde(default = "Utc::now")]
    pub recorded_at: DateTime<Utc>,
}

/// The read model of a run: what the API shows. The engine's position is in
/// its checkpoint, not here; this is projected from it after every commit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    #[serde(alias = "_id")]
    pub id: String,
    pub graph_id: String,
    #[serde(default)]
    pub user_request: String,
    pub status: RunStatus,
    #[serde(default)]
    pub parent_run_id: Option<String>,
    /// The id of the person who started it by hand, for statistics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<String>,
    #[serde(default)]
    pub kind: RunKind,
    #[serde(default)]
    pub agent_url: Option<String>,
    /// The definition the run was started with; resuming never uses a newer one.
    #[serde(default)]
    pub workflow_definition: Option<Value>,
    #[serde(default)]
    pub state: Object,
    #[serde(default)]
    pub runner_workspaces: Vec<RunnerWorkspace>,
    #[serde(default)]
    pub current_step: Option<String>,
    #[serde(default)]
    pub step_statuses: BTreeMap<String, StepStatus>,
    #[serde(default)]
    pub step_inputs: Object,
    #[serde(default)]
    pub step_outputs: Object,
    #[serde(default)]
    pub waiting_transition: Option<WaitingTransition>,
    #[serde(default)]
    pub pause: Option<RunPause>,
    /// Journal of step starts and routing decisions, for the UI.
    #[serde(default)]
    pub routing_log: Vec<Value>,
    /// Records of dynamic steps, by step id.
    #[serde(default)]
    pub dynamic: Object,
    #[serde(default)]
    pub langsmith_run_id: Option<String>,
    #[serde(default)]
    pub trace_data: Object,
    /// Resumed this often without a step completing: the crash-loop guard.
    #[serde(default)]
    pub recovery_attempts: u32,
    #[serde(default)]
    pub last_recovery_at: Option<DateTime<Utc>>,
    /// Unique per workflow: a redelivered trigger starts no second run.
    #[serde(default)]
    pub trigger_message_id: Option<String>,
    /// Unique per workflow: `{repo}:{pr}:{sha}` for `dedupe: pr_head`.
    #[serde(default)]
    pub pr_head_dedup_key: Option<String>,
    // Ownership: changed only by the lease operations of the run store.
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub lease_expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub heartbeat_at: Option<DateTime<Utc>>,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
}

impl Run {
    /// Started in the chat: see [`super::WorkflowDefinition::is_chat_work`].
    pub fn is_chat_work(&self) -> bool {
        let definition = self.workflow_definition.as_ref();
        definition.and_then(|definition| definition["managed_by"].as_str()) == Some(super::CHAT_ORIGIN)
    }

    pub fn new(id: impl Into<String>, graph_id: impl Into<String>, user_request: impl Into<String>) -> Self {
        let now = Utc::now();
        Self {
            id: id.into(),
            graph_id: graph_id.into(),
            user_request: user_request.into(),
            status: RunStatus::Running,
            parent_run_id: None,
            started_by: None,
            kind: RunKind::Workflow,
            agent_url: None,
            workflow_definition: None,
            state: Object::new(),
            runner_workspaces: Vec::new(),
            current_step: None,
            step_statuses: BTreeMap::new(),
            step_inputs: Object::new(),
            step_outputs: Object::new(),
            waiting_transition: None,
            pause: None,
            routing_log: Vec::new(),
            dynamic: Object::new(),
            langsmith_run_id: None,
            trace_data: Object::new(),
            recovery_attempts: 0,
            last_recovery_at: None,
            trigger_message_id: None,
            pr_head_dedup_key: None,
            owner_id: None,
            epoch: 0,
            lease_expires_at: None,
            heartbeat_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// How a finished run went; `None` while it is not finished.
    pub fn outcome(&self) -> Option<RunOutcome> {
        match self.status {
            RunStatus::Completed if self.step_statuses.values().any(|s| *s == StepStatus::Failed) => {
                Some(RunOutcome::CompletedWithErrors)
            }
            RunStatus::Completed => Some(RunOutcome::Succeeded),
            RunStatus::Failed => Some(RunOutcome::Failed),
            RunStatus::Cancelled => Some(RunOutcome::Cancelled),
            RunStatus::Rejected => Some(RunOutcome::Rejected),
            _ => None,
        }
    }
}

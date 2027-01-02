use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

use super::{Document, Ownership};
use crate::step::Step;
use crate::Object;

/// Shared company memory (gbrain) level. What a step gets is the lower of its
/// agent's and its workflow's. Anything unknown reads as `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BrainAccess {
    #[default]
    None,
    Read,
    Write,
}

impl<'de> Deserialize<'de> for BrainAccess {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(match value.as_str().map(|s| s.trim().to_lowercase()).as_deref() {
            Some("read") => Self::Read,
            Some("write") => Self::Write,
            _ => Self::None,
        })
    }
}

/// The definition repository an item is synced from.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ItemSource {
    pub repo_id: String,
    pub repo_name: String,
    pub path: String,
    pub commit: String,
    pub mode: String,
    pub blob: String,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowDefinition {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub steps: Vec<Step>,
    /// Steps run once when a run ends, whatever its status.
    #[serde(default)]
    pub on_finish: Vec<Step>,
    #[serde(default)]
    pub ui: Object,
    #[serde(default)]
    pub readonly: bool,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "yes")]
    pub use_meta_llm: bool,
    #[serde(default = "yes")]
    pub fail_on_quota: bool,
    #[serde(default)]
    pub use_storage: bool,
    #[serde(default)]
    pub brain_access: BrainAccess,
    #[serde(default)]
    pub brain_write_prefixes: Vec<String>,
    /// Users, by id or email, who may answer every approval of the workflow
    /// although their level leaves it out. A step can name more.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approvers: Vec<String>,
    /// Keep only this many finished runs; for workflows that tick often.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_runs: Option<u32>,
    /// Most runs at once; more queue. `None`: no limit. What counts is the
    /// stored definition, not the one a run was started with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<u32>,
    #[serde(default)]
    pub integration: Option<String>,
    #[serde(default)]
    pub managed_by: Option<String>,
    #[serde(default)]
    pub default_key: Option<String>,
    #[serde(default)]
    pub pack_version: Option<String>,
    /// Carrier created it switched off and nobody saved it since, so a setup
    /// may switch it on. Else it is off because somebody wants that.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub awaits_setup: bool,
    #[serde(default)]
    pub source: Option<ItemSource>,
    #[serde(flatten)]
    pub ownership: Ownership,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
}

/// The workflows with this id, or with more after a `-`, are carrier's: each
/// user has one, which the work they start in the chat belongs to.
pub const CHAT_WORK: &str = "chat-work";
/// `managed_by` of these workflows. Nobody but carrier can set it.
pub const CHAT_ORIGIN: &str = "chat";

/// Which workflow is meant, for what outlives it: its id can be taken again
/// once it is deleted, by anybody who creates workflows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRef {
    pub id: String,
    /// Set when it is created and never changed; `None`: not known.
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    /// Belongs to the deployment. People can neither create nor delete these,
    /// and those read from files have the times of the files.
    #[serde(default)]
    pub readonly: bool,
}

impl WorkflowRef {
    /// Whether both are the same workflow, not only of the same id.
    pub fn is_same(&self, other: &Self) -> bool {
        // Not every store keeps more than milliseconds.
        let made = |workflow: &Self| workflow.created_at.map(|at| at.timestamp_millis());
        self.id == other.id
            && self.readonly == other.readonly
            && (self.readonly || made(self).is_some() && made(self) == made(other))
    }
}

impl From<&WorkflowDefinition> for WorkflowRef {
    fn from(workflow: &WorkflowDefinition) -> Self {
        Self { id: workflow.id.clone(), created_at: Some(workflow.created_at), readonly: workflow.readonly }
    }
}

impl WorkflowDefinition {
    /// Whether `id` is one of [`CHAT_WORK`], however it is spelled: a store may
    /// keep definitions as files whose names do not tell cases apart.
    pub(super) fn is_chat_work_id(id: &str) -> bool {
        let (start, rest) = id.split_at_checked(CHAT_WORK.len()).unwrap_or_default();
        start.eq_ignore_ascii_case(CHAT_WORK) && (rest.is_empty() || rest.starts_with('-'))
    }

    /// Whether carrier keeps it for [`CHAT_WORK`]. Somebody's own workflow may
    /// have such an id from before they were reserved.
    pub fn is_chat_work(&self) -> bool {
        self.managed_by.as_deref() == Some(CHAT_ORIGIN)
    }

    pub fn step(&self, id: &str) -> Option<&Step> {
        self.steps.iter().find(|s| s.id == id)
    }

    /// Everybody named as an approver of `step`.
    pub fn approvers_of(&self, step: &str) -> Vec<String> {
        let step = self.steps.iter().chain(&self.on_finish).find(|s| s.id == step);
        self.approvers.iter().cloned().chain(step.into_iter().flat_map(Step::approvers)).collect()
    }

    /// Everybody named as an approver anywhere in it.
    pub fn all_approvers(&self) -> Vec<String> {
        let steps = self.steps.iter().chain(&self.on_finish);
        self.approvers.iter().cloned().chain(steps.flat_map(Step::approvers)).collect()
    }
}

impl Document for WorkflowDefinition {
    const COLLECTION: &'static str = "workflow_definitions";
    const KIND: &'static str = "workflow";
    fn id(&self) -> &str {
        &self.id
    }
}

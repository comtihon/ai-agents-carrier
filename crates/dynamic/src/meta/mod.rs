//! The meta-agent: the one participant that sees the whole plan. Whenever
//! something happens that fixed rules cannot settle (a [`Situation`]) it is
//! asked what to do and answers with actions, which are checked before they
//! are applied.

mod llm;
mod prompt;
mod schema;

use async_trait::async_trait;
use carrier_core::ports::Usage;
use carrier_core::{Error, Object};
use serde::{Deserialize, Deserializer, Serialize};

use crate::config::{DynamicConfig, JobSpec};
use crate::record::{DynamicRecord, Situation};

pub use llm::LlmMetaAgent;
pub(crate) use llm::NOBODY_ANSWERS;
pub(crate) use prompt::roster;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// `jobs`: they may depend on existing ones.
    AddJobs,
    /// `job_id`, `changes`: only while the job does not run.
    UpdateJob,
    /// `job_ids`, `text`: do these again, and everything after them.
    Rewind,
    /// `job_ids`, `text`: take jobs out of the plan.
    Remove,
    /// `job_id`, `text`: answer the job's question.
    Answer,
    /// `job_id`, `text`, `interrupt`, `restart`: tell a job something.
    Message,
    /// `text`, `job_id`: only a person can answer it.
    AskHuman,
    /// `text`: end the step, a person must act. Only in `bypass`.
    NeedsHuman,
    /// `text`: the work is done; what is unfinished is dropped.
    Finish,
    /// `text`: the request cannot be done.
    Fail,
}

impl ActionKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::AddJobs => "add_jobs",
            Self::UpdateJob => "update_job",
            Self::Rewind => "rewind",
            Self::Remove => "remove",
            Self::Answer => "answer",
            Self::Message => "message",
            Self::AskHuman => "ask_human",
            Self::NeedsHuman => "needs_human",
            Self::Finish => "finish",
            Self::Fail => "fail",
        }
    }

    /// Changes which work is done.
    pub(crate) fn rearranges(self) -> bool {
        matches!(self, Self::Rewind | Self::Remove | Self::UpdateJob | Self::AddJobs)
    }
}

/// Models write `null` for a field that does not apply.
fn or_default<'de, T: Default + Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<T, D::Error> {
    Option::<T>::deserialize(d).map(Option::unwrap_or_default)
}

/// One step of a decision. Which fields matter depends on the kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetaAction {
    pub kind: ActionKind,
    #[serde(default, deserialize_with = "or_default")]
    pub jobs: Vec<JobSpec>,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub job_ids: Vec<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub text: String,
    /// Cut the agent's current turn short.
    #[serde(default, deserialize_with = "or_default")]
    pub interrupt: bool,
    /// Stop the agent and start the job over.
    #[serde(default, deserialize_with = "or_default")]
    pub restart: bool,
    #[serde(default, deserialize_with = "or_default")]
    pub changes: Object,
}

impl MetaAction {
    pub fn new(kind: ActionKind) -> Self {
        Self {
            kind,
            jobs: Vec::new(),
            job_id: None,
            job_ids: Vec::new(),
            text: String::new(),
            interrupt: false,
            restart: false,
            changes: Object::new(),
        }
    }

    /// Every job it names.
    pub(crate) fn targets(&self) -> impl Iterator<Item = &String> {
        self.job_id.iter().filter(|id| !id.is_empty()).chain(&self.job_ids)
    }
}

/// What the meta-agent decided: actions, applied in order.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MetaDecision {
    pub summary: String,
    pub actions: Vec<MetaAction>,
}

impl MetaDecision {
    pub(crate) fn has(&self, kind: ActionKind) -> bool {
        self.actions.iter().any(|a| a.kind == kind)
    }
}

/// What the meta-agent is shown.
pub struct MetaView<'a> {
    pub request: &'a str,
    pub config: &'a DynamicConfig,
    /// The agents it may use, as text.
    pub roster: &'a str,
    pub record: &'a DynamicRecord,
    pub situations: &'a [Situation],
}

/// Every problem with a decision; empty = it can be applied.
pub type Check<'a> = &'a (dyn Fn(&MetaDecision) -> Vec<String> + Sync);

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum MetaError {
    /// It answered, but with nothing that can be applied.
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Unreachable(#[from] Error),
}

/// Decides about situations. [`LlmMetaAgent`] asks a model; tests play one.
#[async_trait]
pub trait MetaAgent: Send + Sync {
    /// A decision that `check` accepts. Tokens are added to `usage` whether it
    /// succeeds or not.
    async fn decide(&self, view: MetaView<'_>, check: Check<'_>, usage: &mut Usage) -> Result<MetaDecision, MetaError>;
}

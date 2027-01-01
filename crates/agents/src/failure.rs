//! Why an agent step did not succeed.

use carrier_core::{Error, Object};

use crate::limits::UsageLimit;

/// The agent ran but did not achieve the step.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Unmet {
    /// Shown as the step's error.
    pub message: String,
    /// The short cause.
    pub reason: String,
    /// What of the output still maps to workflow state; shown next to the error.
    pub mapped: Object,
    /// What the agent wrote, if it asked for a person without a reason.
    pub reply: Option<String>,
    /// Only a person can fix it: retrying the agent cannot help.
    pub needs_human: bool,
    /// Turned down by the quality gate or the output contract, rather than
    /// reported by the agent itself.
    pub rejected: bool,
}

/// What an agent step can end with instead of a result.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AgentError {
    #[error("{}", .0.message)]
    Unmet(Box<Unmet>),
    /// The runtime behind `key` is out of quota.
    #[error("{}", .limit.message)]
    Limited { key: String, limit: Box<UsageLimit> },
    /// The run was stopped.
    #[error("cancelled")]
    Cancelled,
    #[error(transparent)]
    Other(#[from] Error),
}

impl From<Unmet> for AgentError {
    fn from(unmet: Unmet) -> Self {
        Self::Unmet(Box::new(unmet))
    }
}

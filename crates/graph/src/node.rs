use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{State, StepFailure};

/// What a suspended node waits for. `kind` is the caller's vocabulary
/// (`approval`, `agent`, `quota`, ...); `payload` is shown to whoever resumes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Interrupt {
    pub kind: String,
    pub payload: Value,
}

impl Interrupt {
    pub fn new(kind: impl Into<String>, payload: Value) -> Self {
        Self { kind: kind.into(), payload }
    }
}

/// Everything a node may know about the execution it is part of.
#[derive(Debug, Clone)]
pub struct NodeContext {
    pub run_id: String,
    pub node: String,
    /// Names this visit: no other of the run has the same, and it stays the
    /// same when the visit is continued after a crash or a suspension.
    pub id: u64,
    /// Snapshot of the state when the step started.
    pub state: Arc<State>,
    /// How many times this step has started, this one included, since the run
    /// was last retried or restarted.
    pub visit: u32,
    /// 1 for the first try of this visit; higher after a transient error.
    pub attempt: u32,
    /// The value [`crate::Command::Resume`] delivered, when continuing a suspension.
    pub resume: Option<Value>,
    /// What the node stored when it suspended or asked to run again.
    pub scratch: Option<Value>,
    /// An earlier execution of this attempt was cut off before it was
    /// committed: the process died, the run was stopped, or another branch
    /// failed it. Effects of that execution may exist.
    pub recovered: bool,
    /// The claim on the run this execution works under, see
    /// [`crate::Engine::with_lease`]. A run that has a newer one belongs to
    /// somebody else.
    pub lease: u64,
    /// Cancelled when the run stops, fails or is taken over by another process.
    /// The step's own future is dropped right after, so this only matters to
    /// work it handed to other tasks or threads.
    pub cancel: CancellationToken,
}

#[derive(Debug, Clone, PartialEq)]
pub enum NodeOutcome {
    /// The step succeeded; the update is merged into the state.
    Done(State),
    /// The step decided not to run (a falsy `when` guard); not counted as a
    /// visit.
    Skipped,
    /// The step failed and recorded it. Only a fan-in, or the step itself via
    /// a loop-back route, may follow; anything else fails the run.
    Failed { update: State, error: String },
    /// The step failed but the run carries on (`ignore_errors`).
    SoftFailed { update: State, error: String },
    /// The step waits for something outside the process. `scratch` comes back
    /// in [`NodeContext::scratch`] together with the resume value.
    Suspend { interrupt: Interrupt, update: State, scratch: Option<Value> },
    /// The step is not finished: run it again after `after`, in the same visit
    /// and attempt, holding no task until then. For polling something that
    /// takes minutes or hours. The time is stored, so a restart neither
    /// shortens nor repeats the wait.
    ///
    /// `scratch` comes back in [`NodeContext::scratch`]; a resume value does
    /// not come back, so keep what is still needed of it.
    Again { after: Duration, update: State, scratch: Value },
}

impl NodeOutcome {
    /// A successful step that changes nothing.
    pub fn done() -> Self {
        Self::Done(State::new())
    }

    /// A successful step that writes one key.
    pub fn set(key: impl Into<String>, value: impl Into<Value>) -> Self {
        Self::Done(State::from_iter([(key.into(), value.into())]))
    }

    /// Run the step again after `after`, changing no state.
    pub fn again(after: Duration, scratch: Value) -> Self {
        Self::Again { after, update: State::new(), scratch }
    }

    pub fn suspend(interrupt: Interrupt) -> Self {
        Self::Suspend { interrupt, update: State::new(), scratch: None }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NodeError {
    /// Worth another try under the node's [`crate::RetryPolicy`].
    #[error("{0}")]
    Transient(String),
    /// Fails the run at this step.
    #[error("{0}")]
    Fatal(String),
    /// Ends the run as cancelled, not failed: its subject is gone.
    #[error("{0}")]
    CancelRun(String),
}

impl NodeError {
    pub fn fatal(error: impl std::fmt::Display) -> Self {
        Self::Fatal(error.to_string())
    }

    pub fn transient(error: impl std::fmt::Display) -> Self {
        Self::Transient(error.to_string())
    }

    pub(crate) fn at(&self, node: &str) -> StepFailure {
        StepFailure { node: node.to_owned(), error: self.to_string() }
    }
}

/// One step of a graph.
///
/// `run` may be called again for the same visit after a crash, a transient
/// error, a suspension or [`NodeOutcome::Again`], so external effects must be idempotent or guarded
/// through [`NodeContext::scratch`].
#[async_trait]
pub trait Node: Send + Sync {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError>;
}

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::control::control;
use crate::execution::Execution;
use crate::{
    Checkpoint, Checkpointer, EngineError, Graph, Inbox, Interrupt, Overwrite, Reducer, State, StepFailure, Target,
    TokenStatus,
};

// ── what the outside sees ───────────────────────────────────────────────────

/// How a finished step went.
#[derive(Debug, Clone, PartialEq)]
pub enum StepResult {
    Done,
    Skipped,
    Failed(String),
    /// Failed, and the run carried on.
    SoftFailed(String),
}

/// Something that happened to a run. Emitted after it was committed.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Started {
        node: String,
        visit: u32,
        attempt: u32,
        /// The step goes on after [`Event::Sleeping`]: the same visit.
        woken: bool,
    },
    Finished {
        node: String,
        result: StepResult,
        update: State,
    },
    Retrying {
        node: String,
        attempt: u32,
        at: DateTime<Utc>,
        error: String,
    },
    Suspended {
        node: String,
        interrupt: Interrupt,
    },
    /// The step runs again at `until`; it has not finished.
    Sleeping {
        node: String,
        until: DateTime<Utc>,
    },
    Resumed {
        node: String,
    },
    Routed {
        from: String,
        to: Target,
        reason: String,
        starts_at: Option<DateTime<Utc>>,
    },
    /// A branch arrived at a first-wins fan-in that had already proceeded.
    Superseded {
        node: String,
    },
    /// `node` ended the run: its subject is gone.
    Cancelled {
        node: String,
        reason: String,
    },
}

/// Projects committed transitions into a read model (a run document, a UI).
///
/// Delivery is at-most-once: after a crash between commit and delivery, rebuild
/// the projection from the checkpoint. An error stops the run's execution here.
#[async_trait]
pub trait Observer: Send + Sync {
    async fn on_commit(&self, checkpoint: &Checkpoint, events: &[Event]) -> Result<(), EngineError>;
}

/// Ignores every event.
pub struct NullObserver;

#[async_trait]
impl Observer for NullObserver {
    async fn on_commit(&self, _: &Checkpoint, _: &[Event]) -> Result<(), EngineError> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Suspended {
    pub node: String,
    pub interrupt: Interrupt,
}

/// Why execution returned.
#[derive(Debug, Clone, PartialEq)]
pub enum Progress {
    Completed(State),
    Failed {
        failure: StepFailure,
        state: State,
    },
    /// A step declared the run's subject gone.
    Cancelled {
        reason: String,
        state: State,
    },
    /// Every remaining branch waits for [`Command::Resume`].
    Paused {
        waiting: Vec<Suspended>,
        state: State,
    },
    /// [`RunHandle::stop`] was called; the run can be continued with
    /// [`Command::Recover`].
    Stopped,
}

/// What to do with a run.
#[derive(Debug, Clone)]
pub enum Command {
    /// Begin at the graph's entry.
    Start(State),
    /// Create a checkpoint at `node`, e.g. for a run another engine began.
    Seed { node: String, state: State },
    /// Continue from the last commit, re-running steps that were interrupted.
    /// A run that already ended reports how, again.
    Recover,
    /// Deliver the value a suspended step waits for.
    Resume { node: String, value: Value },
    /// Continue a failed run: the failed step starts afresh, without the value
    /// it was resumed with; the other branches go on where they were.
    Retry,
    /// Go back to `node` with the state it last started from.
    RestartFrom(String),
}

// ── engine ──────────────────────────────────────────────────────────────────

/// Executes one graph. Cheap to clone.
#[derive(Clone)]
pub struct Engine {
    pub(crate) graph: Arc<Graph>,
    pub(crate) store: Arc<dyn Checkpointer>,
    pub(crate) observer: Arc<dyn Observer>,
    pub(crate) reducer: Arc<dyn Reducer>,
}

impl Engine {
    pub fn new(graph: Arc<Graph>, store: Arc<dyn Checkpointer>) -> Self {
        Self { graph, store, observer: Arc::new(NullObserver), reducer: Arc::new(Overwrite) }
    }

    #[must_use]
    pub fn with_observer(mut self, observer: Arc<dyn Observer>) -> Self {
        self.observer = observer;
        self
    }

    #[must_use]
    pub fn with_reducer(mut self, reducer: Arc<dyn Reducer>) -> Self {
        self.reducer = reducer;
        self
    }

    /// Execute without outside control.
    pub async fn run(&self, run_id: &str, command: Command) -> Result<Progress, EngineError> {
        let (_handle, inbox) = control();
        self.execute(run_id, command, inbox).await
    }

    /// Apply `command` and execute until the run ends, pauses or is stopped.
    pub async fn execute(&self, run_id: &str, command: Command, inbox: Inbox) -> Result<Progress, EngineError> {
        let mut events = Vec::new();
        let checkpoint = self.prepare(run_id, command, &mut events).await?;
        Execution::new(self, checkpoint, events, inbox).run().await
    }

    async fn prepare(
        &self,
        run_id: &str,
        command: Command,
        events: &mut Vec<Event>,
    ) -> Result<Checkpoint, EngineError> {
        let stored = self.store.load(run_id).await?;
        let mut checkpoint = match command {
            Command::Start(state) => {
                if stored.is_some() {
                    return Err(EngineError::AlreadyStarted(run_id.to_owned()));
                }
                return Ok(Checkpoint::at(run_id, self.graph.entry(), state));
            }
            Command::Seed { node, state } => {
                self.require_node(&node)?;
                let mut checkpoint = Checkpoint::at(run_id, Some(&node), state);
                checkpoint.seq = stored.map_or(0, |c| c.seq);
                return Ok(checkpoint);
            }
            Command::RestartFrom(node) => {
                self.require_node(&node)?;
                let stored = stored.ok_or_else(|| EngineError::UnknownRun(run_id.to_owned()))?;
                let state = self.store.load_entry(run_id, &node).await?.unwrap_or(stored.state);
                let mut checkpoint = Checkpoint::at(run_id, Some(&node), state);
                checkpoint.seq = stored.seq;
                return Ok(checkpoint);
            }
            Command::Recover => stored.ok_or_else(|| EngineError::UnknownRun(run_id.to_owned()))?,
            Command::Resume { node, value } => {
                let mut checkpoint = stored.ok_or_else(|| EngineError::UnknownRun(run_id.to_owned()))?;
                if !deliver(&mut checkpoint, &node, value) {
                    return Err(EngineError::NotWaiting { run_id: run_id.to_owned(), node });
                }
                events.push(Event::Resumed { node });
                checkpoint
            }
            Command::Retry => {
                let mut checkpoint = stored.ok_or_else(|| EngineError::UnknownRun(run_id.to_owned()))?;
                let mut any = false;
                for token in &mut checkpoint.tokens {
                    if matches!(token.status, TokenStatus::Failed { .. }) {
                        token.status = TokenStatus::Ready;
                        token.attempt = 1;
                        token.recovered = false;
                        // A stored answer (an agent's failure) would only
                        // fail the step the same way again.
                        token.resume = None;
                        token.scratch = None;
                        any = true;
                    }
                }
                if !any {
                    return Err(EngineError::NothingToRetry(run_id.to_owned()));
                }
                checkpoint.visits.clear();
                checkpoint
            }
        };
        // The next commit fences out whoever still runs these steps.
        checkpoint.interrupt_running();
        Ok(checkpoint)
    }

    fn require_node(&self, node: &str) -> Result<(), EngineError> {
        match self.graph.node(node) {
            Some(_) => Ok(()),
            None => Err(EngineError::UnknownNode(node.to_owned())),
        }
    }
}

/// Hand `value` to the step suspended at `node`; false when there is none.
pub(crate) fn deliver(checkpoint: &mut Checkpoint, node: &str, value: Value) -> bool {
    let waiting =
        checkpoint.tokens.iter_mut().find(|t| t.node == node && matches!(t.status, TokenStatus::Suspended { .. }));
    match waiting {
        Some(token) => {
            token.status = TokenStatus::Ready;
            token.resume = Some(value);
            true
        }
        None => false,
    }
}

//! A durable workflow graph engine.
//!
//! A [`Graph`] is a validated set of nodes and edges. An [`Engine`] executes it
//! as a set of **tokens**, one per active branch. Every transition of a token
//! is committed to a [`Checkpointer`] before its effects become visible, so a
//! run can always be continued by another process from its last committed step:
//!
//! * **restart**: a token that was `Running` when the process died runs again
//!   (at-least-once), flagged with [`NodeContext::recovered`];
//! * **human in the loop**: a node returns [`NodeOutcome::Suspend`]; the run
//!   pauses with nothing in memory until [`Command::Resume`] delivers a value;
//! * **timed wait**: a node returns [`NodeOutcome::Again`] and is run again at
//!   the stored time, whichever process executes the run by then;
//! * **retry**: a failed token stays in the checkpoint; [`Checkpoint::start_afresh`]
//!   lets it go on, [`Checkpoint::moved_to`] goes back to an earlier step;
//! * **fencing**: commits compare-and-swap on the sequence number, so two
//!   processes can never both advance one run.
//!
//! The crate knows nothing about workflows, agents or databases.

mod branches;
mod checkpoint;
mod control;
mod engine;
mod error;
mod execution;
mod graph;
mod memory;
mod node;
mod replay;

pub use checkpoint::{Checkpoint, Checkpointer, Fork, LostRace, StoreError, Token, TokenStatus, Tolerated};
pub use control::{control, Inbox, ResumeError, RunHandle};
pub use engine::{Command, Engine, Event, NullObserver, Observer, Progress, StepResult, Suspended};
pub use error::{EngineError, StepFailure};
pub use graph::{
    BuildError, Edges, FixedRouter, Graph, GraphBuilder, JoinPolicy, NodeKind, NodeSpec, RetryPolicy, Route, Router,
    Target,
};
pub use memory::MemoryCheckpointer;
pub use node::{Interrupt, Node, NodeContext, NodeError, NodeOutcome};
pub use replay::Passage;

/// Run state: a flat JSON object every node reads from and writes to.
pub type State = serde_json::Map<String, serde_json::Value>;

/// Merges a node's update into the state. The default overwrites key by key.
pub trait Reducer: Send + Sync {
    fn merge(&self, state: &mut State, update: State);
}

/// Last write wins for every key.
#[derive(Debug, Default, Clone, Copy)]
pub struct Overwrite;

impl Reducer for Overwrite {
    fn merge(&self, state: &mut State, update: State) {
        state.extend(update);
    }
}

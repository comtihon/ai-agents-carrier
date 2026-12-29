//! The application core: workflow definitions, their compilation into durable
//! graphs, and the life of runs.
//!
//! Wiring, in order: build a [`StepRegistry`] (step types that start or resume
//! runs get a [`DeferredRuns`]), a [`Compiler`], the [`RunService`], connect
//! the [`DeferredRuns`], then start [`RunService::watch_abandoned`] and
//! [`Scheduler::run`], the two loops this crate has.

pub mod compile;
mod control;
pub mod definition;
pub mod instance;
pub mod maintenance;
pub mod on_finish;
pub mod outputs;
pub mod packs;
mod registry;
pub mod runs;
pub mod scheduler;
pub mod trace;

use std::time::Duration;

pub use compile::Compiler;
pub use definition::Definitions;
pub use registry::StepRegistry;
pub use runs::{DeferredRuns, OrphanJobs, RunConfig, RunDeps, RunService, WaitingAgents};
pub use scheduler::{Scheduler, SchedulerConfig, SchedulerDeps};

/// `interval` give or take a fifth, so that replicas started together do not
/// poll in lock-step.
fn jitter(interval: Duration) -> Duration {
    let random = f64::from(uuid::Uuid::new_v4().as_bytes()[0]) / 255.0;
    interval.mul_f64(0.8 + 0.4 * random)
}

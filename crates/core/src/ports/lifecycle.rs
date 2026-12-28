use async_trait::async_trait;

use crate::interrupt::Resume;
use crate::model::{Run, RunStatus};
use crate::Result;

/// Continues suspended runs for carrier's own components: the quota queue, an
/// agent callback, a chat reply. User actions go through the run service with
/// a caller instead.
#[async_trait]
pub trait RunResumer: Send + Sync {
    /// Deliver `value` to the step waiting for it: `step_id`, or the only step
    /// that accepts such a value. Returns once the value is stored.
    /// [`crate::Error::Conflict`] when nothing waits for it.
    async fn resume(&self, run_id: &str, step_id: Option<&str>, value: Resume) -> Result<()>;

    /// `None` when the run does not exist.
    async fn status(&self, run_id: &str) -> Result<Option<RunStatus>>;
}

/// Told when a run is over, to free what it still holds: agents, volumes,
/// workspaces, open approval cases, stored files. Must be idempotent; an error
/// is logged and never changes the run.
#[async_trait]
pub trait RunListener: Send + Sync {
    /// The run reached a terminal status (`run.status`); `on_finish` steps ran.
    /// A failed run may be retried: keep what a retry needs.
    async fn ended(&self, run: &Run) -> Result<()>;

    /// The run is about to be deleted.
    async fn deleted(&self, run: &Run) -> Result<()> {
        let _ = run;
        Ok(())
    }
}

//! Deleting what is stored for a run.

use std::collections::HashMap;

use carrier_core::model::{Run, RunStatus};
use carrier_core::ports::RunFilter;
use carrier_core::{Error, Result};
use futures::stream::{self, StreamExt};

use super::RunService;

/// Old runs looked up in one go. More of them at once is a limit lowered by
/// hand; what the rest holds is then found by their ids alone.
const LOOKED_UP: u32 = 500;
/// Deleted runs cleaned up after at the same time.
const AT_ONCE: usize = 8;

impl RunService {
    /// Delete the finished runs of a workflow beyond the newest `keep`.
    pub(super) async fn prune(&self, workflow_id: &str, keep: u32) {
        // Read first: what a run holds is written in its document.
        let mut old = self.old_runs(workflow_id, keep).await.unwrap_or_else(|error| {
            tracing::warn!(workflow = workflow_id, %error, "could not read old runs");
            HashMap::new()
        });
        let pruned = match self.deps().runs.prune(workflow_id, keep).await {
            Ok(pruned) => pruned,
            Err(error) => {
                tracing::warn!(workflow = workflow_id, %error, "could not prune old runs");
                return;
            }
        };
        let runs = pruned.into_iter().map(|id| old.remove(&id).unwrap_or_else(|| Run::new(id, workflow_id, "")));
        let runs: Vec<Run> = runs.collect();
        stream::iter(&runs).for_each_concurrent(AT_ONCE, |run| self.dispose(run)).await;
    }

    /// Delete one run for good if it has ended and nobody holds it, with its
    /// jobs and everything stored for them. Whether it was; a run somebody
    /// retries at the same moment stays whole.
    pub async fn discard(&self, run_id: &str) -> Result<bool> {
        // Read first: what a run holds is written in its document.
        let Some(run) = self.deps().runs.get(run_id).await? else { return Ok(false) };
        let of_run = RunFilter {
            parent_run_id: Some(run_id.to_owned()),
            include_jobs: true,
            limit: LOOKED_UP,
            ..RunFilter::default()
        };
        let mut known = vec![run];
        known.extend(self.deps().runs.list(&of_run).await?.0);
        let deleted = self.deps().runs.delete_ended(run_id).await?;
        if deleted.is_empty() {
            return Ok(false);
        }
        self.stop_agents(run_id).await;
        let mut known: HashMap<String, Run> = known.into_iter().map(|run| (run.id.clone(), run)).collect();
        let runs = deleted.into_iter().map(|id| known.remove(&id).unwrap_or_else(|| Run::new(id, "", "")));
        let runs: Vec<Run> = runs.collect();
        stream::iter(&runs).for_each_concurrent(AT_ONCE, |run| self.dispose(run)).await;
        Ok(true)
    }

    async fn old_runs(&self, workflow_id: &str, keep: u32) -> Result<HashMap<String, Run>> {
        use RunStatus::{Cancelled, Completed, Failed, Rejected};
        let finished = RunFilter {
            workflow_ids: Some(vec![workflow_id.to_owned()]),
            statuses: vec![Completed, Failed, Cancelled, Rejected],
            offset: keep,
            limit: LOOKED_UP,
            ..RunFilter::default()
        };
        let mut old = self.deps().runs.list(&finished).await?.0;
        let mut jobs = Vec::new();
        for run in &old {
            let of_run = RunFilter {
                parent_run_id: Some(run.id.clone()),
                include_jobs: true,
                limit: LOOKED_UP,
                ..RunFilter::default()
            };
            jobs.extend(self.deps().runs.list(&of_run).await?.0);
        }
        old.append(&mut jobs);
        Ok(old.into_iter().map(|run| (run.id.clone(), run)).collect())
    }

    /// Free what `run` still holds and delete all that is stored for it except
    /// its document. An error is logged and stops nothing.
    pub(super) async fn dispose(&self, run: &Run) {
        for listener in &self.deps().listeners {
            if let Err(error) = listener.deleted(run).await {
                tracing::warn!(run = %run.id, %error, "cleaning up after a deleted run failed");
            }
        }
        if let Err(error) = self.erase(&run.id).await {
            tracing::warn!(run = %run.id, %error, "could not delete what the run stored");
        }
    }

    async fn erase(&self, run_id: &str) -> Result<()> {
        self.deps().checkpoints.delete(run_id).await.map_err(Error::internal)?;
        self.0.mailbox.clear(run_id).await?;
        match &self.deps().outputs {
            Some(outputs) => outputs.delete_run(run_id).await,
            None => Ok(()),
        }
    }
}

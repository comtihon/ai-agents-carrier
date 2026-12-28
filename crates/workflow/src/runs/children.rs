//! Job runs: the attempts of a dynamic step, each a run of its own that no
//! execution holds.

use std::collections::HashSet;
use std::sync::Arc;

use carrier_core::model::{Run, RunKind, RunStatus};
use carrier_core::ports::RunFilter;
use carrier_core::{Result, Value};
use serde::Deserialize;

use super::document::{show_ended, RunWriter};
use super::RunService;

/// What a record in `run.dynamic` says about its job runs.
#[derive(Deserialize)]
struct Plan {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    jobs: Vec<PlannedJob>,
}

#[derive(Deserialize)]
struct PlannedJob {
    #[serde(default)]
    attempts: Vec<Attempt>,
}

#[derive(Deserialize)]
struct Attempt {
    #[serde(default)]
    child_run_id: Option<String>,
}

impl Plan {
    fn is_over(&self) -> bool {
        matches!(self.status.as_deref(), Some("completed" | "failed" | "needs_human"))
    }
}

/// The job runs a dynamic step of `run` still counts on: it attaches to them
/// again by itself, whichever process executes it. Those that stopped to ask
/// belong to it as well: the next attempt goes on in their files.
fn planned(run: &Run) -> HashSet<String> {
    let read = |(step, record): (&String, &Value)| {
        let plan = Plan::deserialize(record);
        plan.inspect_err(|error| tracing::warn!(run = %run.id, %step, %error, "a stored plan cannot be read")).ok()
    };
    let plans = run.dynamic.iter().filter(|(_, record)| !record.is_null()).filter_map(read);
    let jobs = plans.filter(|plan| !plan.is_over()).flat_map(|plan| plan.jobs);
    jobs.flat_map(|job| job.attempts).filter_map(|attempt| attempt.child_run_id).collect()
}

impl RunService {
    /// End every unfinished job run of a run that does not go on.
    pub(super) async fn close_children(&self, run_id: &str, reason: &str) {
        self.close_unplanned(run_id, &HashSet::new(), reason).await;
    }

    /// End the unfinished job runs that `run`, which goes on, has no use for.
    pub(super) async fn close_orphans(&self, run: &Run, reason: &str) {
        self.close_unplanned(&run.id, &planned(run), reason).await;
    }

    async fn close_unplanned(&self, run_id: &str, planned: &HashSet<String>, reason: &str) {
        let filter = RunFilter {
            parent_run_id: Some(run_id.to_owned()),
            include_jobs: true,
            statuses: RunStatus::INCOMPLETE.to_vec(),
            limit: 500,
            ..RunFilter::default()
        };
        let children = match self.deps().runs.list(&filter).await {
            Ok((children, _)) => children,
            Err(error) => {
                tracing::warn!(run = run_id, %error, "could not look for the run's jobs");
                return;
            }
        };
        for child in children.into_iter().filter(|c| c.kind == RunKind::Job && !planned.contains(&c.id)) {
            if let Err(error) = self.close_job(&child.id, reason).await {
                tracing::warn!(run = run_id, job = %child.id, %error, "could not stop a job of the run");
            }
        }
    }

    /// End a job run and free what it holds.
    pub(super) async fn close_job(&self, job_id: &str, reason: &str) -> Result<()> {
        self.stop_agents(job_id).await;
        let Some(claimed) = self.claim(job_id, true).await? else { return Ok(()) };
        let writer = RunWriter::new(Arc::clone(&self.deps().runs), &claimed);
        let ended = writer.edit(|run| show_ended(run, RunStatus::Cancelled, Some(reason))).await?;
        self.release(&writer, false).await;
        self.tell_ended(&ended).await;
        Ok(())
    }

    pub(super) async fn tell_ended(&self, run: &Run) {
        for listener in &self.deps().listeners {
            if let Err(error) = listener.ended(run).await {
                tracing::warn!(run = %run.id, %error, "cleaning up after the run failed");
            }
        }
    }
}

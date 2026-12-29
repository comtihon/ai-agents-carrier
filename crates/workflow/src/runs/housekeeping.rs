//! Maintenance jobs around runs; system workflows run them.

use std::time::Duration;

use async_trait::async_trait;
use carrier_core::interrupt::{Resume, Waiting};
use carrier_core::model::{Run, RunKind, RunStatus};
use carrier_core::ports::{MaintenanceJob, RunFilter, RunResumer};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{TimeDelta, Utc};

use super::RunService;

/// Most runs looked at in one pass.
const LIMIT: u32 = 500;
/// More than an agent that answers in the chat gets.
const LONGEST_ANSWER: TimeDelta = TimeDelta::hours(2);

/// Finds runs whose detached agent died without calling back.
pub struct WaitingAgents(pub RunService);

/// Key-value namespace of agents that did not answer the last check.
const SILENT: &str = "silent_agents";
const SILENT_TTL: Duration = Duration::from_secs(15 * 60);

impl WaitingAgents {
    /// Whether the agent is gone: silent twice in a row, since one that just
    /// finished stops answering moments before its output arrives.
    async fn is_gone(&self, run: &Run, agent_url: &str) -> Result<bool> {
        let deps = self.0.deps();
        for runtime in &deps.runtimes {
            if runtime.is_alive(agent_url).await {
                deps.values.delete(SILENT, &run.id).await?;
                return Ok(false);
            }
        }
        let seen = deps.values.get(SILENT, &run.id).await?;
        if seen.as_ref().and_then(Value::as_str) == Some(agent_url) {
            deps.values.delete(SILENT, &run.id).await?;
            return Ok(true);
        }
        deps.values.set(SILENT, &run.id, agent_url.into(), Some(SILENT_TTL)).await?;
        Ok(false)
    }
}

#[async_trait]
impl MaintenanceJob for WaitingAgents {
    fn name(&self) -> &'static str {
        "runs.waiting_agents"
    }

    fn description(&self) -> &'static str {
        "Fails runs whose agent container is gone and will not report its output."
    }

    async fn run(&self, _params: Object) -> Result<Value> {
        let service = &self.0;
        let filter = RunFilter { statuses: vec![RunStatus::WaitingAgent], limit: LIMIT, ..RunFilter::default() };
        let (waiting, _) = service.deps().runs.list(&filter).await?;
        let mut failed = Vec::new();
        for run in &waiting {
            service.renew_detached(run).await;
            for (step, waiting) in service.waiting(run).await? {
                let Waiting::Agent { agent_url } = waiting else { continue };
                if !self.is_gone(run, &agent_url).await? {
                    continue;
                }
                let lost = Resume::AgentFailed { error: "Agent pod health check failed".into() };
                match service.resume(&run.id, Some(&step), lost).await {
                    Ok(()) => failed.push(run.id.clone()),
                    // It answered after all.
                    Err(Error::Conflict(_)) => {}
                    Err(error) => tracing::warn!(run = %run.id, %error, "could not fail a run without agent"),
                }
            }
        }
        Ok(json!({ "checked": waiting.len(), "failed": failed }))
    }
}

/// Ends jobs of dynamic steps whose run is over or gone.
pub struct OrphanJobs(pub RunService);

#[async_trait]
impl MaintenanceJob for OrphanJobs {
    fn name(&self) -> &'static str {
        "runs.orphan_jobs"
    }

    fn description(&self) -> &'static str {
        "Stops jobs of dynamic steps whose run is no longer active."
    }

    async fn run(&self, _params: Object) -> Result<Value> {
        let filter = RunFilter {
            statuses: RunStatus::INCOMPLETE.to_vec(),
            include_jobs: true,
            limit: LIMIT,
            ..RunFilter::default()
        };
        let (open, _) = self.0.deps().runs.list(&filter).await?;
        let mut closed = Vec::new();
        for job in open.iter().filter(|run| run.kind == RunKind::Job) {
            let left_behind = match &job.parent_run_id {
                Some(parent) => self.0.status(parent).await?.is_none_or(RunStatus::is_terminal),
                // An answer in the chat, which removes its run itself.
                None => job.created_at < Utc::now() - LONGEST_ANSWER,
            };
            if left_behind {
                self.0.close_job(&job.id, "Parent run is no longer active").await?;
                closed.push(&job.id);
            }
        }
        Ok(json!({ "closed": closed }))
    }
}

//! Carrier's own housekeeping as workflows: visible, editable, and switched
//! off like any other.

use std::time::Duration;

use async_trait::async_trait;
use carrier_core::{Result, Value};

use super::pack::{Pack, PackWorkflow};
use super::scopes::{IntegrationScopes, GLOBAL};
use crate::maintenance::{MaintenanceJobs, SYSTEM};

const FILES: [&str; 16] = [
    include_str!("system/waiting-agents.yaml"),
    include_str!("system/quota-queue.yaml"),
    include_str!("system/agent-volumes.yaml"),
    include_str!("system/warm-pods.yaml"),
    include_str!("system/definition-repos.yaml"),
    include_str!("system/proxy-releases.yaml"),
    include_str!("system/github-wait-checks.yaml"),
    include_str!("system/github-reconcile.yaml"),
    include_str!("system/github-merge-queue.yaml"),
    include_str!("system/github-release-claims.yaml"),
    include_str!("system/gbrain-events.yaml"),
    include_str!("system/approvals.yaml"),
    include_str!("system/data-streams.yaml"),
    include_str!("system/orphan-jobs.yaml"),
    include_str!("system/autoclean.yaml"),
    include_str!("system/usage-statistics.yaml"),
];

/// The housekeeping workflows for the jobs this deployment has. One whose job
/// is missing is left out until there is such a job.
///
/// `intervals`: how often some of the jobs run, by job name, in place of what
/// their file says. Zero switches the workflow off. Like the rest of a pack
/// this counts when a workflow is first created or reset; afterwards the stored
/// workflow is what people changed it to.
pub fn system_pack(jobs: &MaintenanceJobs, intervals: &[(&str, Duration)]) -> Result<Pack> {
    let available: Vec<&str> = jobs.list().map(|(name, _)| name).collect();
    let runs_available_jobs = |workflow: &PackWorkflow| {
        let named = workflow.definition.steps.iter().filter_map(|s| s.config.get("job").and_then(Value::as_str));
        named.into_iter().all(|job| available.contains(&job))
    };
    let mut workflows = FILES.iter().map(|text| PackWorkflow::parse(text)).collect::<Result<Vec<_>>>()?;
    let steps = || workflows.iter().flat_map(|w| &w.definition.steps);
    for job in available.iter().filter(|job| !steps().any(|s| s.config.get("job") == Some(&Value::from(**job)))) {
        tracing::warn!(job, "no system workflow runs this maintenance job");
    }
    workflows.retain(runs_available_jobs);
    for (job, interval) in intervals {
        for workflow in workflows.iter_mut().filter(|w| runs_job(w, job)) {
            set_interval(workflow, *interval);
        }
    }
    Ok(Pack { integration: SYSTEM.to_owned(), workflows, agents: Vec::new(), earlier: Vec::new(), on_request: false })
}

/// The jobs the shipped workflows run, sorted, whether this deployment has them
/// or not.
pub fn system_jobs() -> Result<Vec<String>> {
    let workflows = FILES.iter().map(|text| PackWorkflow::parse(text)).collect::<Result<Vec<_>>>()?;
    let steps = workflows.iter().flat_map(|workflow| &workflow.definition.steps);
    let mut jobs: Vec<String> = steps.filter_map(|step| step.config.get("job")?.as_str().map(str::to_owned)).collect();
    jobs.sort_unstable();
    Ok(jobs)
}

fn runs_job(workflow: &PackWorkflow, job: &str) -> bool {
    workflow.definition.steps.iter().any(|step| step.config.get("job").and_then(Value::as_str) == Some(job))
}

fn set_interval(workflow: &mut PackWorkflow, interval: Duration) {
    if interval.is_zero() {
        workflow.enabled = false;
        return;
    }
    for step in workflow.definition.steps.iter_mut().filter(|step| step.config.contains_key("every")) {
        step.config.insert("every".into(), format!("{}s", interval.as_secs().max(1)).into());
    }
}

/// Always there, for the whole carrier.
pub struct SystemIntegration;

#[async_trait]
impl IntegrationScopes for SystemIntegration {
    fn name(&self) -> &str {
        SYSTEM
    }

    fn label(&self) -> &str {
        "System"
    }

    fn step_types(&self) -> &'static [&'static str] {
        &["maintenance"]
    }

    async fn active_scope(&self, _team_id: Option<&str>) -> Result<Option<String>> {
        Ok(Some(GLOBAL.to_owned()))
    }

    async fn configured_scope(&self, team_id: Option<&str>) -> Result<Option<String>> {
        Ok(team_id.is_none().then(|| GLOBAL.to_owned()))
    }

    async fn all_scopes(&self) -> Result<Vec<String>> {
        Ok(vec![GLOBAL.to_owned()])
    }
}

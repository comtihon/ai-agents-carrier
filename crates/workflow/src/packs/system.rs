//! Carrier's own housekeeping as workflows: visible, editable, and switched
//! off like any other.

use async_trait::async_trait;
use carrier_core::{Result, Value};

use super::pack::{Pack, PackWorkflow};
use super::scopes::{IntegrationScopes, GLOBAL};
use crate::maintenance::{MaintenanceJobs, SYSTEM};

const FILES: [&str; 11] = [
    include_str!("system/waiting-agents.yaml"),
    include_str!("system/quota-queue.yaml"),
    include_str!("system/agent-volumes.yaml"),
    include_str!("system/warm-pods.yaml"),
    include_str!("system/definition-repos.yaml"),
    include_str!("system/proxy-releases.yaml"),
    include_str!("system/github-wait-checks.yaml"),
    include_str!("system/github-reconcile.yaml"),
    include_str!("system/approvals.yaml"),
    include_str!("system/data-streams.yaml"),
    include_str!("system/orphan-jobs.yaml"),
];

/// The housekeeping workflows for the jobs this deployment has. One whose job
/// is missing is left out until there is such a job.
pub fn system_pack(jobs: &MaintenanceJobs) -> Result<Pack> {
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
    Ok(Pack { integration: SYSTEM.to_owned(), workflows, agents: Vec::new() })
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

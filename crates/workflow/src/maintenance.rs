//! Housekeeping, started by workflows: the `maintenance` step runs a
//! [`MaintenanceJob`] by name. Nothing in the code base schedules one.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::ports::MaintenanceJob;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{Error, Object, Result};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use serde::Deserialize;

/// The integration that owns carrier's own housekeeping workflows.
pub const SYSTEM: &str = "system";

/// The jobs this deployment has.
#[derive(Default)]
pub struct MaintenanceJobs {
    jobs: BTreeMap<&'static str, Arc<dyn MaintenanceJob>>,
}

impl MaintenanceJobs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fails when the name is taken.
    pub fn register(&mut self, job: Arc<dyn MaintenanceJob>) -> Result<()> {
        let name = job.name();
        match self.jobs.insert(name, job) {
            None => Ok(()),
            Some(_) => Err(Error::Internal(format!("maintenance job '{name}' is registered twice"))),
        }
    }

    /// `(name, description)` of every job.
    pub fn list(&self) -> impl Iterator<Item = (&'static str, &'static str)> + '_ {
        self.jobs.values().map(|job| (job.name(), job.description()))
    }
}

/// `maintenance`: one pass of a housekeeping job; its summary is the output.
/// Only administrators may save one.
pub struct MaintenanceStep {
    jobs: Arc<MaintenanceJobs>,
}

impl MaintenanceStep {
    pub fn new(jobs: Arc<MaintenanceJobs>) -> Self {
        Self { jobs }
    }
}

#[derive(Deserialize)]
struct Config {
    job: String,
    #[serde(default)]
    params: Option<Object>,
}

impl StepType for MaintenanceStep {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "maintenance", label: "Maintenance", integration: Some(SYSTEM), trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits::default()
    }

    /// A job this deployment lacks is no reason to refuse the definition: the
    /// packs are the same everywhere, and the step says so when it runs.
    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let Config { job, params } = step.parse()?;
        let found = self.jobs.jobs.get(job.as_str()).cloned();
        Ok(Arc::new(JobNode {
            job: found.ok_or(job),
            params: params.unwrap_or_default(),
            output_key: step.output_key_or_id().to_owned(),
        }))
    }

    fn admin_only(&self, step: &Step) -> Option<String> {
        Some(format!("step '{}': only administrators may run maintenance jobs", step.id))
    }
}

struct JobNode {
    /// The job, or the name nobody registered.
    job: std::result::Result<Arc<dyn MaintenanceJob>, String>,
    params: Object,
    output_key: String,
}

#[async_trait]
impl Node for JobNode {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        let job = self.job.as_ref().map_err(|name| {
            NodeError::Fatal(format!(
                "step '{}': this carrier has no maintenance job '{name}'; its integration may not be configured",
                ctx.node
            ))
        })?;
        Ok(NodeOutcome::set(&self.output_key, job.run(self.params.clone()).await?))
    }
}

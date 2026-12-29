use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use carrier_core::ports::MaintenanceJob;
use carrier_core::{Error, Object, Result, Value};
use carrier_workflow::{OrphanJobs, RunService, WaitingAgents};

/// A maintenance job of the run service. The step that runs jobs exists before
/// that service does, so the job finds it when it runs.
struct RunJob {
    name: &'static str,
    description: &'static str,
    make: fn(RunService) -> Box<dyn MaintenanceJob>,
    runs: RunSlot,
}

/// Filled once the run service exists. Weak: the service owns the step types,
/// which own the jobs.
pub type RunSlot = Arc<OnceLock<Weak<RunService>>>;

/// Every job of the run service.
pub fn run_jobs(runs: &RunSlot) -> [Arc<dyn MaintenanceJob>; 2] {
    let job = |name, description, make| -> Arc<dyn MaintenanceJob> {
        Arc::new(RunJob { name, description, make, runs: Arc::clone(runs) })
    };
    [
        job(
            "runs.waiting_agents",
            "Fails runs whose agent container is gone and will not report its output.",
            |runs| Box::new(WaitingAgents(runs)),
        ),
        job("runs.orphan_jobs", "Stops jobs of dynamic steps whose run is no longer active.", |runs| {
            Box::new(OrphanJobs(runs))
        }),
    ]
}

#[async_trait]
impl MaintenanceJob for RunJob {
    fn name(&self) -> &'static str {
        self.name
    }

    fn description(&self) -> &'static str {
        self.description
    }

    async fn run(&self, params: Object) -> Result<Value> {
        let runs = self.runs.get().and_then(Weak::upgrade);
        let runs = runs.ok_or_else(|| Error::Unavailable("the run service is not running".into()))?;
        (self.make)(RunService::clone(&runs)).run(params).await
    }
}

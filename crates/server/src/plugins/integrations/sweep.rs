use async_trait::async_trait;
use carrier_core::ports::MaintenanceJob;
use carrier_core::{json, Object, Result, Value};
use carrier_integrations::github::WaitChecksJob;

/// The job with the budget of the deployment, which goes before the one its
/// system workflow has written down.
pub(super) struct BudgetedSweep {
    pub job: WaitChecksJob,
    pub max_evaluations: u32,
}

#[async_trait]
impl MaintenanceJob for BudgetedSweep {
    fn name(&self) -> &'static str {
        self.job.name()
    }

    fn description(&self) -> &'static str {
        self.job.description()
    }

    async fn run(&self, mut params: Object) -> Result<Value> {
        params.insert("max_gate_evaluations".into(), json!(self.max_evaluations));
        self.job.run(params).await
    }
}

use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use carrier_core::interrupt::Resume;
use carrier_core::model::RunStatus;
use carrier_core::ports::{RunResumer, RunStarter, StartRun};
use carrier_core::{Error, Object, Result};

use super::{Inner, RunService};

/// Stands in for the [`RunService`] while the process is wired up: step types
/// and runtimes need it, and it needs them.
#[derive(Default)]
pub struct DeferredRuns {
    service: OnceLock<Weak<Inner>>,
}

impl DeferredRuns {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Connect the service; later calls have no effect.
    pub fn connect(&self, service: &RunService) {
        let _ = self.service.set(Arc::downgrade(&service.0));
    }

    fn get(&self) -> Result<RunService> {
        let inner = self.service.get().and_then(Weak::upgrade);
        inner.map(RunService).ok_or_else(|| Error::Unavailable("the run service is not running".into()))
    }
}

#[async_trait]
impl RunStarter for DeferredRuns {
    async fn start(&self, request: StartRun) -> Result<String> {
        self.get()?.start(request).await
    }

    async fn check(&self, workflow_id: &str) -> Result<()> {
        self.get()?.check(workflow_id).await
    }

    async fn card(&self, run_id: &str) -> Result<Option<Object>> {
        self.get()?.card(run_id).await
    }

    async fn withdraw(&self, run_id: &str, reason: &str) -> Result<bool> {
        self.get()?.withdraw(run_id, reason).await
    }
}

#[async_trait]
impl RunResumer for DeferredRuns {
    async fn resume(&self, run_id: &str, step_id: Option<&str>, value: Resume) -> Result<()> {
        self.get()?.resume(run_id, step_id, value).await
    }

    async fn status(&self, run_id: &str) -> Result<Option<RunStatus>> {
        self.get()?.status(run_id).await
    }
}

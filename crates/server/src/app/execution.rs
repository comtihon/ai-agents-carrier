use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::{Error, Result};
use carrier_workflow::instance::InstanceRole;
use carrier_workflow::{RunService, Scheduler};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::{upgrades, App, Closing, Process, Services};

/// For running steps to finish or be handed to a peer.
const RUN_PATIENCE: Duration = Duration::from_secs(20);
/// For open requests, event streams included.
const REQUEST_PATIENCE: Duration = Duration::from_secs(10);

/// What only one process of a deployment does while instance takeover is on:
/// fire schedules and pick up abandoned runs.
pub struct Execution {
    scheduler: Arc<Scheduler>,
    runs: Arc<RunService>,
    closing: Vec<Arc<dyn Closing>>,
    /// The token of the scheduler loop, once it runs.
    scheduling: Mutex<Option<CancellationToken>>,
    tasks: TaskTracker,
}

impl Execution {
    pub fn new(scheduler: Arc<Scheduler>, runs: Arc<RunService>, closing: Vec<Arc<dyn Closing>>) -> Self {
        Self { scheduler, runs, closing, scheduling: Mutex::default(), tasks: TaskTracker::new() }
    }

    fn begin(&self) {
        let mut scheduling = self.scheduling.lock().unwrap_or_else(PoisonError::into_inner);
        if scheduling.is_some() {
            return;
        }
        let stop = CancellationToken::new();
        let (scheduler, runs, stopped) = (Arc::clone(&self.scheduler), Arc::clone(&self.runs), stop.clone());
        self.tasks.spawn(async move { scheduler.run(stopped).await });
        self.tasks.spawn(async move { runs.watch_abandoned().await });
        *scheduling = Some(stop);
    }

    /// Safe to call twice: a takeover may have ended execution already.
    async fn end(&self) {
        if let Some(stop) = &*self.scheduling.lock().unwrap_or_else(PoisonError::into_inner) {
            stop.cancel();
        }
        self.runs.shutdown(RUN_PATIENCE).await;
        for closing in &self.closing {
            closing.close().await;
        }
        self.tasks.close();
        if tokio::time::timeout(RUN_PATIENCE, self.tasks.wait()).await.is_err() {
            tracing::warn!("background loops did not stop within {RUN_PATIENCE:?}");
        }
    }
}

#[async_trait]
impl InstanceRole for Execution {
    async fn activate(&self) -> Result<()> {
        self.begin();
        Ok(())
    }

    async fn hand_over(&self) -> Result<()> {
        self.end().await;
        Ok(())
    }
}

/// The loops of a started process.
pub struct Running {
    services: Arc<Services>,
    /// For background work, which has only a weak reference to it.
    _process: Arc<Process>,
    execution: Arc<Execution>,
    stop: CancellationToken,
    tasks: TaskTracker,
}

impl App {
    /// Prepare the database and start the loops. Returns without waiting for
    /// anything slow: the port has to open before a liveness probe gives up.
    pub async fn start(&self) -> Result<Running> {
        let services = Arc::clone(&self.services);
        services.store.ensure_indexes().await?;
        for upgrade in &self.upgrades {
            upgrade.upgrade().await?;
        }
        let (stop, tasks) = (CancellationToken::new(), TaskTracker::new());
        match &services.takeover {
            Some(takeover) => {
                let takeover = Arc::clone(takeover);
                let stopped = stop.clone();
                tasks.spawn(async move { stopped.run_until_cancelled(takeover.run()).await });
            }
            None => self.execution.begin(),
        }
        let (seeded, stopped) = (Arc::clone(&services), stop.clone());
        tasks.spawn(async move {
            let created = stopped.run_until_cancelled(seeded.integrations.seed()).await.unwrap_or_default();
            if !created.is_empty() {
                tracing::info!(?created, "created default workflows");
                seeded.scheduler.workflows_changed();
            }
        });
        let upgraded = Arc::clone(&services);
        tasks.spawn(async move { upgrades::run(&upgraded).await });
        for background in &self.background {
            let (background, stopped) = (Arc::clone(background), stop.clone());
            tasks.spawn(async move { background.run(stopped).await });
        }
        let (process, execution) = (Arc::clone(&self.process), Arc::clone(&self.execution));
        Ok(Running { services, _process: process, execution, stop, tasks })
    }

    /// Serve until `shutdown` resolves, then let go of everything in order:
    /// requests, runs, claims.
    pub async fn serve(
        self,
        listener: TcpListener,
        shutdown: impl std::future::Future<Output = ()> + Send,
    ) -> Result<()> {
        let running = self.start().await?;
        let closing = CancellationToken::new();
        let stopped = closing.clone().cancelled_owned();
        let service = self.router().into_make_service_with_connect_info::<std::net::SocketAddr>();
        let mut server =
            tokio::spawn(async move { axum::serve(listener, service).with_graceful_shutdown(stopped).await });
        let outcome = tokio::select! {
            outcome = &mut server => Some(outcome),
            () = shutdown => None,
        };
        closing.cancel();
        let result = match outcome {
            Some(outcome) => outcome.map_err(Error::internal)?.map_err(Error::internal),
            None => {
                tracing::info!("shutting down");
                if tokio::time::timeout(REQUEST_PATIENCE, &mut server).await.is_err() {
                    // An event stream never ends by itself.
                    server.abort();
                }
                Ok(())
            }
        };
        running.stop().await;
        result
    }
}

impl Running {
    /// Peers continue the runs at once; a successor claims without waiting.
    pub async fn stop(self) {
        self.stop.cancel();
        self.execution.end().await;
        if let Some(takeover) = &self.services.takeover {
            takeover.stop().await;
        }
        self.tasks.close();
        if tokio::time::timeout(RUN_PATIENCE, self.tasks.wait()).await.is_err() {
            tracing::warn!("background tasks did not stop within {RUN_PATIENCE:?}");
        }
    }
}

/// Resolves on SIGTERM or Ctrl-C.
pub async fn shutdown_signal() {
    let interrupt = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => drop(signal.recv().await),
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
}

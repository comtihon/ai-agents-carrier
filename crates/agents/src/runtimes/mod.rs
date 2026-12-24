//! Where agents run.
//!
//! Three layers, each written once:
//!
//! * an [`AgentHost`] starts and removes one agent server (a process, a
//!   container, a Helm release) and knows nothing about what it does;
//! * a protocol drives the server: ACP sessions (`crate::acp`) or the HTTP
//!   protocol of pi-cloud-agent ([`AgentHttp`]);
//! * an [`AgentRuntime`] composes the two: [`HostedRuntime`] for every host,
//!   [`RunnerRuntime`] for connected machines, [`PoolRuntime`] for a pool of
//!   them.
//!
//! A server that serves a model instead of an agent is started and maintained
//! the same way: another [`AgentHost`], with a protocol of its own on top.

mod desk;
mod docker;
mod helm;
mod helm_policy;
mod hosted;
mod http;
mod k8s;
mod local;
mod pool;
mod runner;
mod volumes;
mod waiting;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::{AgentDefinition, RuntimeKind};
use carrier_core::ports::AgentRuntime;
use carrier_core::{json, Error, Result};

pub(crate) use desk::Assignment;
pub use desk::{Desk, LaunchOptions, OnStart};
pub use docker::{DockerHost, RegistryLogin};
pub use helm_policy::HelmPolicy;
pub use hosted::{AgentServers, HostedRuntime, Polling};
pub(crate) use http::final_output;
pub use http::{AgentHttp, AgentState, Poll};
pub use k8s::{AgentVolumes, K8sConfig, K8sHost};
pub use local::LocalHost;
pub use pool::{PoolRuntime, PoolTimes};
pub use runner::RunnerRuntime;
pub use volumes::Volume;
pub(crate) use waiting::{is_over, LOOK_FOR_MACHINE};

use crate::ports::Binding;

/// Which agent server is meant.
#[derive(Debug, Clone, Copy)]
pub struct Place<'a> {
    pub run_id: &'a str,
    pub task_id: &'a str,
    pub agent_id: &'a str,
    /// The host's name for the server the task has, when that is not one
    /// started for this very task (a warm pod); `None` = the task's own.
    pub server: Option<&'a str>,
}

/// A running agent server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub url: String,
    /// What the host calls it; goes back to it in [`Place::server`].
    pub name: String,
}

/// What an agent server is started with.
pub struct HostTask<'a> {
    pub place: Place<'a>,
    pub agent: &'a AgentDefinition,
    /// Besides `AGENT_PORT`, `BACKEND_CALLBACK_URL` and `RUN_ID`, which the
    /// host sets.
    pub env: BTreeMap<String, String>,
    pub health_timeout: Option<u64>,
    pub volume: Option<&'a Volume>,
}

/// Runs agent servers in one kind of environment.
#[async_trait]
pub trait AgentHost: Send + Sync {
    fn kind(&self) -> RuntimeKind;

    /// Where an agent here reaches carrier.
    fn callback_url(&self) -> String;

    /// What the grants of an agent here are bound to.
    fn binding(&self, place: Place<'_>) -> Binding {
        let _ = place;
        Binding::Bearer
    }

    /// A server that can take the task at once, if there is one: the task's
    /// own, or one an earlier step of the run left. Nobody else gets it then.
    async fn running(&self, place: Place<'_>) -> Option<Server>;

    /// Start a server and wait until it is healthy. Leaves nothing behind when
    /// it fails. A server of the same place is replaced. Errors may quote the
    /// environment: the caller removes its values.
    async fn start(&self, task: HostTask<'_>) -> Result<Server>;

    /// A variable the server of this place was started with, read from where
    /// the host keeps it. This is how a secret made for a server survives a
    /// restart of carrier without being stored by it.
    async fn variable(&self, place: Place<'_>, name: &str) -> Option<String>;

    /// Remove the server of this place. Best effort, idempotent.
    async fn stop(&self, place: Place<'_>);

    /// The task is done. A host may keep the server for the run's next step.
    async fn finished(&self, place: Place<'_>, agent_url: &str) {
        let _ = agent_url;
        self.stop(place).await;
    }

    /// Remove every server of a run.
    async fn cleanup(&self, run_id: &str) -> Result<()>;
}

/// The runtimes of a deployment by kind.
#[derive(Clone, Default)]
pub struct Runtimes {
    by_kind: Vec<Arc<dyn AgentRuntime>>,
}

impl Runtimes {
    pub fn new(runtimes: Vec<Arc<dyn AgentRuntime>>) -> Self {
        Self { by_kind: runtimes }
    }

    pub fn get(&self, kind: RuntimeKind) -> Result<&Arc<dyn AgentRuntime>> {
        self.by_kind
            .iter()
            .find(|r| r.kind() == kind)
            .ok_or_else(|| Error::Unavailable(format!("runtime {} is not available on this carrier", json!(kind))))
    }

    pub fn all(&self) -> impl Iterator<Item = &Arc<dyn AgentRuntime>> {
        self.by_kind.iter()
    }
}

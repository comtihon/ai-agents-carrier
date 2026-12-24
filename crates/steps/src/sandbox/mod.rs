//! Running Python scripts. Every sandboxed runtime executes the same
//! `bootstrap.py`, which installs a seccomp allow-list or refuses to run.

mod child;
mod docker;
mod k8s;
mod payload;

use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{ScriptOutput, ScriptRequest, ScriptRunner};
use carrier_core::{Error, Result, Value};
use serde::Deserialize;

pub use child::HostScripts;

/// Where a sandboxed script runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxRuntime {
    /// A child process of the backend.
    #[default]
    Local,
    /// A throw-away container.
    Docker,
    /// A one-shot pod.
    K8s,
}

impl SandboxRuntime {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Docker => "docker",
            Self::K8s => "k8s",
        }
    }

    pub fn named(name: Option<&str>) -> Result<Self> {
        match name.map(str::trim) {
            None | Some("" | "local") => Ok(Self::Local),
            Some("docker") => Ok(Self::Docker),
            Some("k8s") => Ok(Self::K8s),
            Some(other) => Err(Error::Invalid(format!(
                "Unknown sandbox runtime '{other}'. Valid values are: 'local', 'docker', 'k8s'."
            ))),
        }
    }

    /// A workspace is restored into the container's own volume, so that a
    /// large one never lands on the backend's disk.
    pub fn has_workspaces(self) -> bool {
        self != Self::Local
    }
}

#[derive(Debug, Clone)]
pub struct SandboxConfig {
    /// Interpreter of the `local` runtime.
    pub python: String,
    /// Image of the `docker` and `k8s` runtimes.
    pub image: String,
    pub memory_mb: u64,
    /// Kubernetes namespace of sandbox pods.
    pub namespace: String,
    /// Disk of a pod for a workspace, and as much again for its archive.
    pub workspace_limit_mb: u64,
    /// Disk of a pod for a data stream.
    pub data_limit_mb: u64,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            python: "python3".into(),
            image: "python:3.12-slim".into(),
            memory_mb: 512,
            namespace: "langgraph".into(),
            workspace_limit_mb: 10_240,
            data_limit_mb: 2048,
        }
    }
}

/// The isolated [`ScriptRunner`]; picks the runtime each request names.
pub struct Sandbox {
    config: SandboxConfig,
}

impl Sandbox {
    pub fn new(config: SandboxConfig) -> Self {
        Self { config }
    }

    async fn execute(&self, request: ScriptRequest) -> Result<ScriptOutput> {
        let runtime = SandboxRuntime::named(request.runtime.as_deref())?;
        if request.workspace.is_some() && !runtime.has_workspaces() {
            return Err(Error::Invalid(format!(
                "a workspace needs sandbox_runtime 'docker' or 'k8s', not '{}'",
                runtime.as_str()
            )));
        }
        match runtime {
            SandboxRuntime::Local => child::run_sandboxed(&self.config, request).await,
            SandboxRuntime::Docker => docker::run(&self.config, request).await,
            SandboxRuntime::K8s => k8s::run(&self.config, request).await,
        }
    }
}

#[async_trait]
impl ScriptRunner for Sandbox {
    async fn run(&self, request: ScriptRequest) -> Result<Value> {
        self.execute(request).await.map(|done| done.output)
    }

    async fn run_in_workspace(&self, request: ScriptRequest) -> Result<ScriptOutput> {
        self.execute(request).await
    }
}

fn timed_out(timeout: Duration) -> Error {
    Error::Upstream(format!("sandboxed script timed out after {}s", timeout.as_secs_f64()))
}

/// Runs `cleanup` in the background when dropped, so a sandbox goes away on
/// success, on failure and when the run is cancelled, and never delays any.
struct OnDrop<F: Future<Output = ()> + Send + 'static>(Option<F>);

impl<F: Future<Output = ()> + Send + 'static> OnDrop<F> {
    fn new(cleanup: F) -> Self {
        Self(Some(cleanup))
    }
}

impl<F: Future<Output = ()> + Send + 'static> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let (Some(cleanup), Ok(runtime)) = (self.0.take(), tokio::runtime::Handle::try_current()) {
            runtime.spawn(cleanup);
        }
    }
}

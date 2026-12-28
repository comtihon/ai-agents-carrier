//! The `helm` CLI and the few cluster calls it does not cover.

use std::process::Stdio;

use async_trait::async_trait;
use carrier_core::{Error, Result};
use k8s_openapi::api::core::v1::{PersistentVolumeClaim, Pod, Secret};
use kube::api::{Api, DeleteParams, ListParams, PostParams};
use kube::Client;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::OnceCell;

#[derive(Debug, Clone, Default)]
pub(super) struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `helm`; replaced in tests.
#[async_trait]
pub(super) trait Helm: Send + Sync {
    /// `stdin`: a secret that must not be seen in the process list.
    async fn run(&self, args: Vec<String>, stdin: Option<&str>) -> Result<Output>;
}

pub(super) struct HelmCli;

#[async_trait]
impl Helm for HelmCli {
    async fn run(&self, args: Vec<String>, stdin: Option<&str>) -> Result<Output> {
        let failed = |e: std::io::Error| Error::Unavailable(format!("cannot run helm: {e}"));
        let mut child = Command::new("helm")
            .args(args)
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // A run that is stopped removes its releases right after.
            .kill_on_drop(true)
            .spawn()
            .map_err(failed)?;
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(text.as_bytes()).await.map_err(failed)?;
        }
        let output = child.wait_with_output().await.map_err(failed)?;
        Ok(Output {
            ok: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// The namespace agents run in; replaced in tests.
#[async_trait]
pub(super) trait Cluster: Send + Sync {
    /// The phase of a release's pod, or why its container does not run;
    /// `None` without a pod.
    async fn pod_status(&self, release: &str) -> Result<Option<String>>;
    /// Remove the lock an interrupted `helm` left behind.
    async fn unlock(&self, release: &str) -> Result<()>;
    /// Fine when it exists.
    async fn create_claim(&self, name: &str) -> Result<()>;
    /// Fine when it is gone.
    async fn delete_claim(&self, name: &str) -> Result<()>;
}

pub(super) struct KubeCluster {
    namespace: String,
    client: OnceCell<Client>,
}

fn is_status(error: &kube::Error, code: u16) -> bool {
    matches!(error, kube::Error::Api(status) if status.code == code)
}

fn unavailable(error: kube::Error) -> Error {
    Error::Unavailable(format!("Kubernetes API: {error}"))
}

impl KubeCluster {
    pub fn new(namespace: &str) -> Self {
        Self { namespace: namespace.to_owned(), client: OnceCell::new() }
    }

    /// Made when it is first needed: most deployments have no cluster.
    async fn client(&self) -> Result<Client> {
        self.client.get_or_try_init(Client::try_default).await.cloned().map_err(unavailable)
    }
}

fn status_of(pod: &Pod) -> String {
    let Some(status) = &pod.status else { return "Unknown".into() };
    let containers = status.init_container_statuses.iter().flatten().chain(status.container_statuses.iter().flatten());
    let trouble = containers.filter_map(|c| c.state.as_ref()).find_map(|state| {
        let waiting = state.waiting.as_ref().and_then(|w| w.reason.clone());
        waiting.or_else(|| state.terminated.as_ref()?.reason.clone().filter(|r| r != "Completed"))
    });
    trouble.or_else(|| status.phase.clone()).unwrap_or_else(|| "Unknown".into())
}

#[async_trait]
impl Cluster for KubeCluster {
    async fn pod_status(&self, release: &str) -> Result<Option<String>> {
        let pods: Api<Pod> = Api::namespaced(self.client().await?, &self.namespace);
        let of_release = ListParams::default().labels(&format!("app.kubernetes.io/instance={release}"));
        Ok(pods.list(&of_release).await.map_err(unavailable)?.items.last().map(status_of))
    }

    async fn unlock(&self, release: &str) -> Result<()> {
        let secrets: Api<Secret> = Api::namespaced(self.client().await?, &self.namespace);
        for status in ["pending-upgrade", "pending-install", "pending-rollback"] {
            let locks = ListParams::default().labels(&format!("name={release},status={status}"));
            for secret in secrets.list(&locks).await.map_err(unavailable)?.items {
                let name = secret.metadata.name.unwrap_or_default();
                secrets.delete(&name, &DeleteParams::default()).await.map_err(unavailable)?;
                tracing::info!(release, secret = name, "deleted a helm lock");
            }
        }
        Ok(())
    }

    async fn create_claim(&self, name: &str) -> Result<()> {
        let claims: Api<PersistentVolumeClaim> = Api::namespaced(self.client().await?, &self.namespace);
        let claim = serde_json::from_value(carrier_core::json!({
            "metadata": { "name": name },
            "spec": { "accessModes": ["ReadWriteOnce"], "resources": { "requests": { "storage": "1Gi" } } },
        }))
        .map_err(Error::internal)?;
        match claims.create(&PostParams::default(), &claim).await {
            Err(error) if !is_status(&error, 409) => Err(unavailable(error)),
            _ => Ok(()),
        }
    }

    async fn delete_claim(&self, name: &str) -> Result<()> {
        let claims: Api<PersistentVolumeClaim> = Api::namespaced(self.client().await?, &self.namespace);
        match claims.delete(name, &DeleteParams::default()).await {
            Err(error) if !is_status(&error, 404) => Err(unavailable(error)),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::{json, Value};
    use carrier_net::test_server::TestServer;

    use super::*;
    use crate::testing::{python_hosts, HttpCall};

    #[tokio::test]
    async fn the_cluster_is_asked_what_the_python_runtime_asks_it() {
        let recorded = python_hosts()["kubernetes"].clone();
        let server = TestServer::with(|request| {
            let call = HttpCall::parse(request);
            match (call.method.as_str(), call.path.rsplit('/').next().unwrap()) {
                ("GET", "secrets") => (200, json!({ "metadata": {}, "items": [{ "metadata": { "name": "lock" } }] })),
                ("GET", "pods") => (200, json!({ "metadata": {}, "items": [] })),
                ("POST", _) => {
                    (409, json!({ "code": 409, "reason": "AlreadyExists", "message": "", "status": "Failure" }))
                }
                (_, "cache") => (404, json!({ "code": 404, "reason": "NotFound", "message": "", "status": "Failure" })),
                _ => (200, json!({ "kind": "Status", "apiVersion": "v1", "status": "Success", "metadata": {} })),
            }
        })
        .await;
        let config = kube::Config::new(server.url().parse().unwrap());
        let client = OnceCell::from(Client::try_from(config).unwrap());
        let cluster = KubeCluster { namespace: "agents".into(), client };

        let mut seen = 0;
        let mut asked = |recorded: &Value| {
            let calls: Vec<HttpCall> = server.requests()[seen..].iter().map(|r| HttpCall::parse(r)).collect();
            seen += calls.len();
            assert_eq!(calls.len(), recorded.as_array().unwrap().len(), "{calls:?}");
            for (mut ours, theirs) in calls.into_iter().zip(HttpCall::list(recorded)) {
                if ours.method == "DELETE" {
                    // Options with nothing in them.
                    assert_eq!(ours.body, json!({}));
                    ours.body = Value::Null;
                }
                if let Some(body) = ours.body.as_object_mut() {
                    // The Python client leaves out what the path says.
                    assert_eq!(body.remove("kind"), Some(json!("PersistentVolumeClaim")));
                    assert_eq!(body.remove("apiVersion"), Some(json!("v1")));
                }
                assert_eq!(ours, theirs);
            }
        };
        cluster.create_claim("cache").await.unwrap();
        let volume = recorded["starts"].as_array().unwrap().iter().find(|case| case["name"] == "volume").unwrap();
        asked(&volume["kubernetes"]);
        cluster.unlock("rel").await.unwrap();
        asked(&recorded["unlock"]);
        assert_eq!(cluster.pod_status("rel").await.unwrap(), None);
        asked(&recorded["pod_status"]);
        cluster.delete_claim("cache").await.unwrap();
        asked(&recorded["delete_claim"]);
    }

    #[test]
    fn the_reason_a_container_does_not_run_says_more_than_the_phase() {
        let status = |status: Value| status_of(&serde_json::from_value(json!({ "status": status })).unwrap());
        assert_eq!(status(json!({ "phase": "Pending" })), "Pending");
        let container = |state: Value| json!({ "name": "a", "image": "", "imageID": "", "ready": false, "restartCount": 0, "state": state });
        let done = container(json!({ "terminated": { "exitCode": 0, "reason": "Completed" } }));
        let waiting = container(json!({ "waiting": { "reason": "ImagePullBackOff" } }));
        let both = json!({ "phase": "Pending", "initContainerStatuses": [done], "containerStatuses": [waiting] });
        assert_eq!(status(both), "ImagePullBackOff");
    }
}

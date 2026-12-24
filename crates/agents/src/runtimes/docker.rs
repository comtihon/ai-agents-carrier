use std::collections::HashMap;

use async_trait::async_trait;
use bollard::auth::DockerCredentials;
use bollard::models::{ContainerCreateBody, HostConfig, PortBinding};
use bollard::query_parameters::{
    CreateContainerOptions, CreateImageOptionsBuilder, InspectContainerOptions, ListContainersOptionsBuilder,
    LogsOptionsBuilder, RemoveContainerOptionsBuilder, StartContainerOptions,
};
use bollard::Docker;
use carrier_core::model::RuntimeKind;
use carrier_core::{Error, Result};
use futures::TryStreamExt;
use tokio::process::Command;

use super::http::Probe;
use super::{AgentHost, AgentHttp, HostTask, Place, Server};

const PORT: &str = "8000";
const PORT_KEY: &str = "8000/tcp";
const RUN_LABEL: &str = "langgraph_run_id";
const TASK_LABEL: &str = "carrier_task";
/// User name of a Google registry login, whose password is a short-lived token.
const GCLOUD_USER: &str = "oauth2accesstoken";

/// Credentials for pulling agent images.
#[derive(Clone)]
pub struct RegistryLogin {
    pub username: String,
    pub password: String,
}

/// Agents as containers, one per task, on the local Docker.
pub struct DockerHost {
    docker: Docker,
    http: AgentHttp,
    login: Option<RegistryLogin>,
    callback_url: String,
}

fn failed(what: &str, error: impl std::fmt::Display) -> Error {
    Error::Upstream(format!("DockerRuntime: {what}: {error}"))
}

struct Container {
    docker: Docker,
    id: String,
}

#[async_trait]
impl Probe for Container {
    async fn died(&self) -> Option<String> {
        let info = self.docker.inspect_container(&self.id, None::<InspectContainerOptions>).await.ok()?;
        let status = info.state?.status?.to_string();
        if matches!(status.as_str(), "exited" | "dead") {
            Some(self.tail().await)
        } else {
            None
        }
    }

    async fn tail(&self) -> String {
        let options = LogsOptionsBuilder::new().stdout(true).stderr(true).tail("30").build();
        match self.docker.logs(&self.id, Some(options)).try_collect::<Vec<_>>().await {
            Ok(lines) => lines.iter().map(ToString::to_string).collect::<String>().trim().to_owned(),
            Err(error) => format!("(could not retrieve logs: {error})"),
        }
    }
}

impl DockerHost {
    /// `callback_url`: carrier as seen from this machine.
    pub fn new(http: AgentHttp, login: Option<RegistryLogin>, callback_url: &str) -> Result<Self> {
        let docker = Docker::connect_with_local_defaults().map_err(|e| Error::Unavailable(format!("Docker: {e}")))?;
        // A container's localhost is the container.
        let callback_url = callback_url
            .replace("://localhost", "://host.docker.internal")
            .replace("://127.0.0.1", "://host.docker.internal");
        Ok(Self { docker, http, login, callback_url })
    }

    async fn credentials(&self) -> Option<DockerCredentials> {
        let login = self.login.clone()?;
        let mut password = login.password;
        if login.username == GCLOUD_USER {
            match Command::new("gcloud").args(["auth", "print-access-token"]).kill_on_drop(true).output().await {
                Ok(output) if output.status.success() => {
                    password = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                }
                _ => tracing::warn!("no fresh token from gcloud, using the configured registry password"),
            }
        }
        Some(DockerCredentials { username: Some(login.username), password: Some(password), ..Default::default() })
    }

    async fn find(&self, label: &str, value: &str, all: bool) -> Result<Vec<String>> {
        let filters = HashMap::from([("label".to_owned(), vec![format!("{label}={value}")])]);
        let options = ListContainersOptionsBuilder::new().all(all).filters(&filters).build();
        let containers =
            self.docker.list_containers(Some(options)).await.map_err(|e| failed("cannot list containers", e))?;
        Ok(containers.into_iter().filter_map(|c| c.id).collect())
    }

    async fn url(&self, id: &str) -> Result<String> {
        let info = self.docker.inspect_container(id, None::<InspectContainerOptions>).await;
        let info = info.map_err(|e| failed("cannot inspect a container", e))?;
        let ports = info.network_settings.and_then(|n| n.ports).unwrap_or_default();
        let bindings = ports.get(PORT_KEY).cloned().flatten().unwrap_or_default();
        let port = bindings.into_iter().find_map(|b| b.host_port);
        let port = port.ok_or_else(|| failed("no published port", id))?;
        Ok(format!("http://localhost:{port}"))
    }

    async fn remove(&self, id: &str) {
        if let Ok(url) = self.url(id).await {
            self.http.terminate(&url).await;
        }
        let options = RemoveContainerOptionsBuilder::new().force(true).v(true).build();
        if let Err(error) = self.docker.remove_container(id, Some(options)).await {
            tracing::warn!(container = id, %error, "could not remove an agent container");
        }
    }

    fn body(&self, image: &str, task: &HostTask<'_>) -> ContainerCreateBody {
        let own = [("AGENT_PORT", PORT), ("BACKEND_CALLBACK_URL", &self.callback_url), ("RUN_ID", task.place.run_id)];
        let mut env = task.env.clone();
        env.extend(own.map(|(name, value)| (name.to_owned(), value.to_owned())));
        let any_port = PortBinding { host_ip: None, host_port: Some("0".into()) };
        ContainerCreateBody {
            image: Some(image.to_owned()),
            labels: Some(HashMap::from([
                (RUN_LABEL.into(), task.place.run_id.to_owned()),
                (TASK_LABEL.into(), task.place.task_id.to_owned()),
            ])),
            env: Some(env.into_iter().map(|(name, value)| format!("{name}={value}")).collect()),
            exposed_ports: Some(vec![PORT_KEY.into()]),
            host_config: Some(HostConfig {
                port_bindings: Some(HashMap::from([(PORT_KEY.into(), Some(vec![any_port]))])),
                // Known by itself on Docker Desktop only.
                extra_hosts: Some(vec!["host.docker.internal:host-gateway".into()]),
                ..HostConfig::default()
            }),
            ..ContainerCreateBody::default()
        }
    }
}

#[async_trait]
impl AgentHost for DockerHost {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Docker
    }

    fn callback_url(&self) -> String {
        self.callback_url.clone()
    }

    async fn running(&self, place: Place<'_>) -> Option<Server> {
        for id in self.find(TASK_LABEL, place.task_id, false).await.ok()? {
            if let Ok(url) = self.url(&id).await {
                if self.http.is_healthy(&url).await {
                    return Some(Server { url, name: place.task_id.to_owned() });
                }
            }
        }
        None
    }

    async fn start(&self, task: HostTask<'_>) -> Result<Server> {
        let image = task.agent.image.as_deref().filter(|i| !i.is_empty()).ok_or_else(|| {
            Error::Invalid(format!(
                "DockerRuntime: agent '{}' has no image configured. Set the agent's image or image_override in the step.",
                task.agent.id
            ))
        })?;
        self.stop(task.place).await;
        // Always: the newest build of a moving tag, and a clear error for an
        // image that cannot be had.
        let pull = CreateImageOptionsBuilder::new().from_image(image).build();
        let pulled = self.docker.create_image(Some(pull), None, self.credentials().await).try_collect::<Vec<_>>().await;
        pulled.map_err(|e| failed(&format!("failed to pull image '{image}'"), e))?;
        let created = self.docker.create_container(None::<CreateContainerOptions>, self.body(image, &task)).await;
        let id = created.map_err(|e| failed("cannot create the container", e))?.id;
        let healthy = async {
            let started = self.docker.start_container(&id, None::<StartContainerOptions>).await;
            started.map_err(|e| failed("cannot start the container", e))?;
            let url = self.url(&id).await?;
            let seconds = task.health_timeout.unwrap_or(task.agent.health_timeout);
            let probe = Container { docker: self.docker.clone(), id: id.clone() };
            let waited = self.http.wait_healthy(&url, seconds, Some(&probe)).await;
            waited
                .map(|()| Server { url, name: task.place.task_id.to_owned() })
                .map_err(|e| Error::Upstream(format!("DockerRuntime: container {e}")))
        };
        let result = healthy.await;
        if result.is_err() {
            self.remove(&id).await;
        }
        result
    }

    async fn variable(&self, place: Place<'_>, name: &str) -> Option<String> {
        for id in self.find(TASK_LABEL, place.task_id, false).await.ok()? {
            let info = self.docker.inspect_container(&id, None::<InspectContainerOptions>).await.ok()?;
            let env = info.config.and_then(|c| c.env).unwrap_or_default();
            let value = env.iter().find_map(|v| v.strip_prefix(name)?.strip_prefix('='));
            if let Some(value) = value {
                return Some(value.to_owned());
            }
        }
        None
    }

    async fn stop(&self, place: Place<'_>) {
        match self.find(TASK_LABEL, place.task_id, true).await {
            Ok(containers) => {
                for id in &containers {
                    self.remove(id).await;
                }
            }
            Err(error) => tracing::warn!(task = place.task_id, %error, "could not stop an agent container"),
        }
    }

    async fn cleanup(&self, run_id: &str) -> Result<()> {
        for id in self.find(RUN_LABEL, run_id, true).await? {
            self.remove(&id).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::agent;

    #[tokio::test]
    async fn a_container_can_reach_carrier_on_its_host() {
        let http = AgentHttp::new(carrier_net::HttpClient::trusted(Default::default()).unwrap());
        let docker = Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION).unwrap();
        let host = DockerHost { docker, ..DockerHost::new(http, None, "http://127.0.0.1:8000").unwrap() };
        let agent = agent("a");
        let place = Place { run_id: "r", task_id: "t", agent_id: "a", server: None };
        let env = [("RUN_ID".to_owned(), "forged".to_owned()), ("X".to_owned(), "1".to_owned())].into();
        let body = host.body("img", &HostTask { place, agent: &agent, env, health_timeout: None, volume: None });
        assert_eq!(
            body.env.unwrap(),
            ["AGENT_PORT=8000", "BACKEND_CALLBACK_URL=http://host.docker.internal:8000", "RUN_ID=r", "X=1"]
        );
        assert_eq!(body.labels.unwrap()[RUN_LABEL], "r");
    }
}

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{AgentProtocol, RuntimeKind};
use carrier_core::ports::{AgentRuntime, AgentTask, Launched};
use carrier_core::{Error, Result};
use carrier_net::mask::REDACTED;
use tokio_util::sync::CancellationToken;

use super::http::AgentHttp;
use super::{AgentHost, Assignment, Desk, HostTask, Place, Server};
use crate::acp::site::{Address, Site};
use crate::acp::{session, Dial, WebSocketDial};
use crate::ports::Binding;
use crate::runners::random_secret;

mod polled;

/// Where acp-web-proxy reads the token its clients must show.
const PROXY_TOKEN: &str = "ACP_PROXY_TOKEN";
/// Shorter values are flags and numbers.
const SHORTEST_SECRET: usize = 8;

/// How agents that speak the HTTP protocol are followed.
#[derive(Debug, Clone, Copy)]
pub struct Polling {
    pub interval: Duration,
    /// Failed polls in a row, and lost tasks, after which the step fails.
    pub max_loops: u32,
}

/// Agents in servers that carrier starts itself.
pub struct HostedRuntime {
    desk: Desk,
    host: Arc<dyn AgentHost>,
    http: AgentHttp,
    polling: Polling,
}

impl HostedRuntime {
    pub fn new(desk: Desk, host: Arc<dyn AgentHost>, http: AgentHttp, polling: Polling) -> Self {
        Self { desk, host, http, polling }
    }

    fn host_task<'a>(job: &'a Assignment, place: Place<'a>) -> HostTask<'a> {
        HostTask {
            place,
            agent: &job.task.agent,
            env: job.task.env.iter().cloned().collect(),
            health_timeout: job.options.health_timeout,
            volume: job.options.volume.as_ref(),
        }
    }

    /// Start a server. What went wrong is told without the variables it got:
    /// a command line or the server's own output may quote them.
    pub(super) async fn start_server(&self, job: &Assignment, task: HostTask<'_>) -> Result<Server> {
        // First: the end of the run looks for servers only where one may be.
        self.desk.update(job, |record| record.host = Some(self.host.kind())).await?;
        let secrets: Vec<String> = task.env.values().filter(|v| v.len() >= SHORTEST_SECRET).cloned().collect();
        self.host.start(task).await.map_err(|error| job.at(error, &secrets))
    }
}

impl Assignment {
    pub(crate) fn place(&self) -> Place<'_> {
        Place { run_id: &self.task.run_id, task_id: &self.options.task_id, agent_id: &self.task.agent.id, server: None }
    }

    /// `error` with the step's name and without `secrets`, its kind kept.
    fn at(&self, error: Error, secrets: &[String]) -> Error {
        let mut message = format!("[step '{}'] {error}", self.task.step_id);
        for secret in secrets {
            message = message.replace(secret, REDACTED);
        }
        match error {
            Error::Invalid(_) => Error::Invalid(message),
            Error::Unavailable(_) => Error::Unavailable(message),
            _ => Error::Upstream(message),
        }
    }
}

#[async_trait]
impl Site for HostedRuntime {
    async fn start(&self, job: &Assignment) -> Result<Address> {
        let token = random_secret()?;
        let mut task = Self::host_task(job, job.place());
        task.env.insert(PROXY_TOKEN.into(), token.clone());
        let server = self.start_server(job, task).await?;
        Ok(Address { agent_url: Some(server.url), token: Some(token) })
    }

    async fn find(&self, job: &Assignment, agent_url: Option<String>) -> Option<Address> {
        let token = self.host.variable(job.place(), PROXY_TOKEN).await?;
        Some(Address { agent_url, token: Some(token) })
    }

    fn dial(&self, address: &Address) -> Result<Arc<dyn Dial>> {
        let url = address.agent_url.as_deref().unwrap_or_default();
        Ok(Arc::new(WebSocketDial::new(url, address.token.as_deref().unwrap_or_default())))
    }

    fn audience(&self, job: &Assignment) -> (Binding, String) {
        (self.host.binding(job.place()), self.host.callback_url())
    }

    async fn stop(&self, job: &Assignment) {
        self.host.stop(job.place()).await;
    }
}

#[async_trait]
impl AgentRuntime for HostedRuntime {
    fn kind(&self) -> RuntimeKind {
        self.host.kind()
    }

    async fn launch(&self, task: AgentTask, cancel: CancellationToken) -> Result<Launched> {
        let job = self.desk.assignment(task)?;
        let work = async {
            match job.task.agent.protocol {
                AgentProtocol::Acp => session::run(&self.desk, &job, self).await,
                AgentProtocol::HttpPoll => {
                    let advanced = self.advance(&job, true).await?;
                    advanced.ok_or_else(|| Error::internal("an agent task did not advance"))
                }
            }
        };
        job.unless_cancelled(work, &cancel).await
    }

    async fn look(&self, task: AgentTask, cancel: CancellationToken) -> Result<Option<Launched>> {
        let job = self.desk.assignment(task)?;
        let work = async {
            match job.task.agent.protocol {
                AgentProtocol::Acp => session::look(&self.desk, &job, self).await,
                AgentProtocol::HttpPoll => self.advance(&job, false).await,
            }
        };
        job.unless_cancelled(work, &cancel).await
    }

    async fn is_alive(&self, agent_url: &str) -> bool {
        self.http.is_healthy(agent_url).await
    }

    async fn cleanup(&self, run_id: &str) -> Result<()> {
        let records = self.desk.records_of(run_id).await?;
        if !records.iter().any(|record| record.may_occupy(self.host.kind())) {
            return Ok(());
        }
        self.host.cleanup(run_id).await
    }
}

impl Assignment {
    /// Do `work` until the run stops. The agent itself is left to
    /// [`AgentRuntime::cleanup`]: a run that only failed or moved to another
    /// replica takes it up again.
    pub(super) async fn unless_cancelled<T>(
        &self,
        work: impl Future<Output = Result<T>>,
        cancel: &CancellationToken,
    ) -> Result<T> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(self.error("the run was stopped")),
            result = work => result,
        }
    }
}

#[cfg(test)]
#[path = "hosted_tests.rs"]
mod tests;

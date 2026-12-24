use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{AgentProtocol, Run, RuntimeKind};
use carrier_core::ports::{AgentRuntime, AgentTask, Launched, MaintenanceJob};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::mask::REDACTED;
use chrono::{DateTime, TimeDelta, Utc};
use tokio_util::sync::CancellationToken;

use super::http::AgentHttp;
use super::{AgentHost, Assignment, Desk, HostTask, K8sHost, Place, Server};
use crate::acp::site::{Address, Site};
use crate::acp::{session, Dial, WebSocketDial};
use crate::model::edit;
use crate::ports::Binding;
use crate::runners::random_secret;

mod polled;

/// Where acp-web-proxy reads the token its clients must show.
const PROXY_TOKEN: &str = "ACP_PROXY_TOKEN";
/// Shorter values are flags and numbers.
const SHORTEST_SECRET: usize = 8;

/// The end of a run removes its servers itself, and a retry begins soon if at
/// all: the sweep keeps out of the way of both.
const SETTLED: TimeDelta = TimeDelta::minutes(5);

/// Removes the servers of agents that nobody needs any more.
pub struct AgentServers {
    /// The runtimes whose servers carrier starts.
    pub runtimes: Vec<Arc<HostedRuntime>>,
    pub k8s: Arc<K8sHost>,
}

#[async_trait]
impl MaintenanceJob for AgentServers {
    /// As workflows stored by other versions call it.
    fn name(&self) -> &'static str {
        "agents.warm_pods"
    }

    fn description(&self) -> &'static str {
        "Removes agent servers whose run is over, and warm pods that nobody used for a day."
    }

    async fn run(&self, _: Object) -> Result<Value> {
        let removed = self.k8s.expire_warm_pods().await?;
        let mut left_behind = 0;
        for runtime in &self.runtimes {
            left_behind += runtime.sweep(Utc::now()).await?;
        }
        Ok(json!({ "removed": removed, "left_behind": left_behind }))
    }
}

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

    /// Remove servers of runs that are over: what [`AgentRuntime::cleanup`]
    /// could not remove, or was not asked to by a process that died.
    async fn sweep(&self, now: DateTime<Utc>) -> Result<u32> {
        let servers = json!({ "host": self.host.kind(), "cleaned": false });
        let records = self.desk.tasks.find(servers.as_object().cloned().unwrap_or_default()).await?;
        let runs: BTreeSet<String> = records.into_iter().map(|record| record.run_id).collect();
        let (mut removed, mut failed) = (0, None);
        for run_id in runs {
            let run = self.desk.runs.get(&run_id).await?;
            let over = |run: Run| run.status.is_terminal() && run.updated_at < now - SETTLED;
            if !run.is_none_or(over) {
                continue;
            }
            match self.cleanup(&run_id).await {
                Ok(()) => removed += 1,
                Err(error) => failed = Some((run_id, error)),
            }
        }
        // Tried again on the next pass. One line: an environment that is gone
        // fails for every run.
        if let Some((run_id, error)) = failed {
            tracing::warn!(kind = ?self.host.kind(), run_id, %error, "agents of runs that are over could not be removed");
        }
        Ok(removed)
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
        self.desk.update(job, |record| (record.host, record.cleaned) = (Some(self.host.kind()), false)).await?;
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
        let mut records = self.desk.records_of(run_id).await?;
        records.retain(|record| record.may_occupy(self.host.kind()));
        if records.is_empty() {
            return Ok(());
        }
        for record in records.iter().filter(|record| record.server.is_some()) {
            let (task_id, agent_id) = (&record.id, &record.agent_id);
            self.host.stop(Place { run_id, task_id, agent_id, server: record.server.as_deref() }).await;
        }
        self.host.cleanup(run_id).await?;
        for record in &records {
            edit(&*self.desk.tasks, &record.id, |record| !std::mem::replace(&mut record.cleaned, true)).await?;
        }
        Ok(())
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

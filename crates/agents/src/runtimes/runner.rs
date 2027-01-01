use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{AgentProtocol, RuntimeKind};
use carrier_core::ports::{AgentRuntime, AgentTask, Launched, Repository};
use carrier_core::{json, Error, Result};
use tokio_util::sync::CancellationToken;

use super::{Assignment, Desk};
use crate::acp::site::{Absence, Address, Site};
use crate::acp::{session, Dial};
use crate::concurrency::acp_agent;
use crate::limits::meters::QuotaMeter;
use crate::model::{AgentLimit, Runner};
use crate::ports::Binding;
use crate::runners::RunnerHub;

/// Agents on machines connected with acp-web-proxy. Nothing is started here:
/// the machine's proxy starts the agent and dials carrier.
pub struct RunnerRuntime {
    desk: Desk,
    hub: Arc<RunnerHub>,
    runners: Arc<dyn Repository<Runner>>,
    base_url: String,
    wait: Duration,
}

impl RunnerRuntime {
    /// `base_url`: carrier's public address, as a machine is outside its
    /// network. `wait`: how long a step waits for its machine.
    pub fn new(
        desk: Desk,
        hub: Arc<RunnerHub>,
        runners: Arc<dyn Repository<Runner>>,
        base_url: &str,
        wait: Duration,
    ) -> Self {
        Self { desk, hub, runners, base_url: base_url.to_owned(), wait }
    }

    pub(super) fn is_connected(&self, runner_id: &str) -> bool {
        self.hub.is_here(runner_id)
    }

    /// Whether this process still serves machines.
    pub(super) fn is_serving(&self) -> bool {
        !self.hub.is_retired()
    }

    pub(crate) async fn machine(&self, job: &Assignment) -> Result<Machine<'_>> {
        let agent = &job.task.agent;
        if agent.protocol != AgentProtocol::Acp {
            let (step, id) = (&job.task.step_id, &agent.id);
            return Err(Error::Invalid(format!(
                "[step '{step}'] agent '{id}' runs on a runner and must use protocol 'acp'"
            )));
        }
        let runner_id = agent.runner_id.as_deref().unwrap_or_default();
        let runner = self.runners.get(runner_id).await?.ok_or_else(|| {
            job.error(format!(
                "runner '{runner_id}' of agent '{}' no longer exists (it was disconnected in carrier); connect the \
                 machine again or pick another agent",
                agent.id
            ))
        })?;
        let acp_agent = acp_agent(agent, Some(&runner));
        let wait = seconds(&job.task, "runner_wait_s").unwrap_or(self.wait);
        Ok(Machine { runtime: self, acp_agent, runner, wait })
    }

    /// `task` with its agent moved to the machine `runner_id`.
    pub(super) fn placed(mut task: AgentTask, runner_id: &str, agent: Option<String>, wait: Duration) -> AgentTask {
        task.agent.default_runtime = RuntimeKind::Runner;
        task.agent.runner_id = Some(runner_id.to_owned());
        task.agent.acp_agent = agent;
        if seconds(&task, "runner_wait_s").is_none() {
            task.agent.agent_input.insert("runner_wait_s".into(), json!(wait.as_secs_f64()));
        }
        task
    }
}

/// A number of seconds in `agent_input`; 0 and absent count as not set.
pub(super) fn seconds(task: &AgentTask, key: &str) -> Option<Duration> {
    let value = task.agent.agent_input.get(key)?;
    let seconds = value.as_f64().or_else(|| value.as_str()?.trim().parse().ok())?;
    Duration::try_from_secs_f64(seconds).ok().filter(|d| !d.is_zero())
}

pub(crate) struct Machine<'a> {
    runtime: &'a RunnerRuntime,
    runner: Runner,
    acp_agent: Option<String>,
    wait: Duration,
}

#[async_trait]
impl Site for Machine<'_> {
    async fn machine(&self) -> Result<Option<Runner>> {
        let now = self.runtime.runners.get(&self.runner.id).await?;
        Ok(Some(now.unwrap_or_else(|| self.runner.clone())))
    }

    fn acp_agent(&self) -> Option<&str> {
        self.acp_agent.as_deref()
    }

    fn is_ready(&self) -> bool {
        self.runtime.hub.is_here(&self.runner.id)
    }

    async fn absence(&self) -> Result<Absence> {
        let hub = &self.runtime.hub;
        Ok(match hub.is_retired() {
            true => Absence::HandedOver,
            false if hub.is_elsewhere(&self.runner.id).await? => Absence::Elsewhere,
            false => Absence::Offline(self.wait),
        })
    }

    async fn start(&self, _: &Assignment) -> Result<Address> {
        Ok(Address::default())
    }

    fn dial(&self, _: &Address) -> Result<Arc<dyn Dial>> {
        Ok(Arc::new(self.runtime.hub.dial(&self.runner.id, self.wait)))
    }

    fn audience(&self, _: &Assignment) -> (Binding, String) {
        let binding = Binding::Runner {
            runner_id: self.runner.id.clone(),
            thumbprint: self.runner.device_key_thumbprint.clone(),
        };
        (binding, self.runtime.base_url.clone())
    }

    async fn set_limit(&self, limit: Option<AgentLimit>) {
        let Some(agent) = &self.acp_agent else { return };
        if let Err(error) = self.runtime.hub.set_limit(&self.runner.id, agent, limit).await {
            tracing::warn!(runner = self.runner.id, agent, %error, "could not store the limit of an agent");
        }
    }

    async fn set_quota(&self, meters: Vec<QuotaMeter>) {
        let Some(agent) = &self.acp_agent else { return };
        if let Err(error) = self.runtime.hub.set_quota(&self.runner.id, agent, meters).await {
            tracing::warn!(runner = self.runner.id, agent, %error, "could not store the quota of an agent");
        }
    }

    async fn restarted(&self) {
        self.runtime.hub.count_restart(&self.runner.id).await;
    }
}

#[async_trait]
impl AgentRuntime for RunnerRuntime {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Runner
    }

    async fn launch(&self, task: AgentTask, cancel: CancellationToken) -> Result<Launched> {
        let job = self.desk.assignment(task)?;
        let site = self.machine(&job).await?;
        job.unless_cancelled(session::run(&self.desk, &job, &site), &cancel).await
    }

    async fn look(&self, task: AgentTask, cancel: CancellationToken) -> Result<Option<Launched>> {
        let job = self.desk.assignment(task)?;
        let site = self.machine(&job).await?;
        job.unless_cancelled(session::look(&self.desk, &job, &site), &cancel).await
    }

    /// Agents on machines are never detached.
    async fn is_alive(&self, _: &str) -> bool {
        false
    }

    async fn cleanup(&self, run_id: &str) -> Result<()> {
        for record in self.desk.records_of(run_id).await? {
            let Some(session) = record.acp else { continue };
            if let (Some(runner_id), Some(connection_id)) = (&session.runner_id, &session.connection_id) {
                self.hub.close_connection(runner_id, connection_id).await;
            }
        }
        Ok(())
    }
}

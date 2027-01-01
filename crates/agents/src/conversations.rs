//! Sessions with agents on connected machines for people instead of steps:
//! the same machines, slots, quota, credentials and policies, but every update
//! goes to whoever follows the session.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::{AgentDefinition, AgentProtocol, Ownership, RuntimeKind};
use carrier_core::ports::AgentTask;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::acp::permission::PermissionPolicy;
use crate::acp::session::talk::{revoke, Subject, TalkPlace};
pub use crate::acp::session::talk::{Ended, Heard, Said, Talk};
use crate::acp::session::Session;
use crate::acp::site::Site;
pub use crate::acp::summary::{certain_len, redact, redact_broken_off, redact_fields, redact_named, redact_request};
use crate::acp::DialError;
use crate::concurrency::{acp_agent, Entry, Slot};
use crate::model::Runner;
use crate::models::{self, Model};
use crate::outcome::OutputPolicy;
use crate::progress::Notes;
use crate::runners::RunnerHub;
use crate::runtimes::{Assignment, LaunchOptions, RunnerRuntime};
use crate::setup::{AgentSetup, SetupContext};
use crate::step::AgentExecutor;

/// A machine that is here can be between two sockets for a moment.
const WAIT: Duration = Duration::from_secs(30);

/// What an agent offers for a conversation.
pub struct Offer {
    /// Empty until the agent worked for carrier once.
    pub models: Vec<Model>,
    /// Why no conversation can start now.
    pub obstacle: Option<String>,
}

/// Whether a turn may begin.
pub enum Turn {
    Granted(Box<Slot>),
    Queued,
    /// The machine is not connected to this process.
    Away,
    Exhausted(String),
}

/// See the module documentation.
pub struct Conversations {
    executor: AgentExecutor,
    runtime: RunnerRuntime,
}

/// The run id of a conversation, which has no run. It names its directory and
/// whom its grants are for.
fn run_id(conversation: &str) -> String {
    format!("chat-{conversation}")
}

fn read(place: &Value) -> Result<TalkPlace> {
    serde_json::from_value(place.clone())
        .map_err(|error| Error::Internal(format!("unreadable place of a chat session: {error}")))
}

fn is_at(place: &TalkPlace, agent: &AgentDefinition, runner: &Runner) -> bool {
    place.runner_id == runner.id && place.acp_agent == agent.acp_agent
}

/// Changes with everything a definition says about how the agent works.
fn fingerprint(agent: &AgentDefinition) -> String {
    let agent =
        AgentDefinition { ownership: Ownership::default(), created_at: None, updated_at: None, ..agent.clone() };
    // Stored, so it must not change with the version of Rust.
    let digest = carrier_net::jws::sha256(json!(agent).to_string());
    digest[..16].iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Runner and directory of the place a [`Talk`] gave.
pub fn directory(place: &Value) -> Option<(&str, &str)> {
    let text = |key: &str| place[key].as_str().filter(|text| !text.is_empty());
    Some((text("runner_id")?, text("cwd")?))
}

impl Conversations {
    /// `base_url`: carrier's public address, as machines reach it.
    pub fn new(executor: AgentExecutor, base_url: &str) -> Self {
        let AgentExecutor { desk, hub, runners, .. } = &executor;
        let runtime = RunnerRuntime::new(desk.clone(), Arc::clone(hub), Arc::clone(runners), base_url, WAIT);
        Self { executor, runtime }
    }

    /// Only an agent on a machine of its own keeps its files and its session
    /// between two turns.
    pub fn supports(agent: &AgentDefinition) -> bool {
        agent.protocol == AgentProtocol::Acp && agent.default_runtime == RuntimeKind::Runner
    }

    pub async fn offer(&self, agent: &AgentDefinition) -> Result<Offer> {
        let runner_id = agent.runner_id.as_deref().unwrap_or_default();
        let Some(runner) = self.executor.runners.get(runner_id).await? else {
            return Ok(Offer { models: Vec::new(), obstacle: Some("Its machine is no longer connected.".into()) });
        };
        let Some(name) = acp_agent(agent, Some(&runner)) else {
            return Ok(Offer { models: Vec::new(), obstacle: Some("Its machine offers no agent.".into()) });
        };
        let models = models::known(&*self.executor.desk.values, &runner.id, &name).await?;
        let obstacle = match self.executor.hub.is_online(&runner.id).await? {
            true => RunnerHub::limit_of(&runner, &name, Utc::now()).map(|limit| limit.message.clone()),
            false => Some(format!("Its machine '{}' is offline.", runner.title())),
        };
        Ok(Offer { models, obstacle })
    }

    /// Ask for the agent's slots for one turn. `since` orders the queue;
    /// `is_running`: the agent works already.
    pub async fn turn(
        &self,
        conversation: &str,
        agent_id: &str,
        since: DateTime<Utc>,
        is_running: bool,
    ) -> Result<Turn> {
        let (agent, runner) = self.agent(agent_id).await?;
        if !self.executor.hub.is_here(&runner.id) {
            return Ok(Turn::Away);
        }
        let name = agent.acp_agent.as_deref().unwrap_or_default();
        if let Some(limit) = RunnerHub::limit_of(&runner, name, Utc::now()).filter(|_| !is_running) {
            return Ok(Turn::Exhausted(limit.message.clone()));
        }
        let run_id = run_id(conversation);
        let entry = Entry {
            id: run_id.clone(),
            run_id,
            step_id: "chat".into(),
            agent_id: agent.id.clone(),
            workflow_id: String::new(),
        };
        let mut slot = self.executor.desk.slots.slot(&agent, Some(&runner), entry, since).await?;
        if is_running {
            slot.retake().await?;
        } else if slot.try_acquire().await?.is_some() {
            return Ok(Turn::Queued);
        }
        Ok(Turn::Granted(Box::new(slot)))
    }

    /// Start the agent, in the session at `place` if there is one, and say what
    /// the person should know about it.
    pub async fn open(
        &self,
        conversation: &str,
        agent_id: &str,
        model: Option<&str>,
        place: Option<&Value>,
    ) -> Result<(Talk, Vec<String>)> {
        let (mut agent, runner) = self.agent(agent_id).await?;
        let definition = fingerprint(&agent);
        if let Some(model) = model {
            choose_model(&mut agent.agent_input, model);
        }
        let earlier = place.and_then(|place| serde_json::from_value::<TalkPlace>(place.clone()).ok());
        if let Some(place) = &earlier {
            // An agent left behind by a process that ended, or by a change of
            // the definition.
            let is_gone = self.stop(place).await?;
            if !is_gone && is_at(place, &agent, &runner) {
                // Two agents must not work in one directory.
                let what = "the machine has not ended the agent of the last turn yet, try again";
                return Err(Error::Unavailable(what.into()));
            }
        }
        // An agent moved to another machine has neither files nor session there.
        let earlier = earlier.filter(|place| is_at(place, &agent, &runner));
        let job = self.assignment(conversation, agent).await?;
        let site = self.runtime.machine(&job).await?;
        let machine = site.machine().await?;
        let session = Session::new(&self.executor.desk, &job, &site, machine);
        session.talk(Arc::clone(&self.executor.hub), earlier.as_ref(), definition).await
    }

    /// Whether the agent at `place` was started with the definition of now, on
    /// the machine that one names.
    pub async fn is_current(&self, agent_id: &str, place: &Value) -> Result<bool> {
        let (agent, runner) = self.agent(agent_id).await?;
        let place = read(place)?;
        Ok(is_at(&place, &agent, &runner) && place.definition == fingerprint(&agent))
    }

    /// Take up the connection at `place`, which has the prompt sent there,
    /// after its first `last_seq` frames. `None` when it is gone for good.
    pub async fn resume(
        &self,
        conversation: &str,
        agent_id: &str,
        place: &Value,
        last_seq: u64,
    ) -> Result<Option<Talk>> {
        let place = read(place)?;
        let (agent, runner) = self.agent(agent_id).await?;
        if !is_at(&place, &agent, &runner) {
            self.stop(&place).await?;
            return Ok(None);
        }
        let job = self.assignment(conversation, agent).await?;
        let dial = self.executor.hub.dial(&runner.id, WAIT);
        let permissions = PermissionPolicy::new(&job.options.setup.blocked_commands, &job.task.agent.agent_input);
        let (desk, hub) = (self.executor.desk.clone(), Arc::clone(&self.executor.hub));
        let scope = place.scope.clone();
        let about = Subject { desk, hub, runner, place, permissions };
        match Talk::resume(Arc::new(dial), about, last_seq).await {
            Ok(talk) => Ok(Some(talk)),
            Err(DialError::Retry(why)) => Err(Error::Unavailable(why)),
            Err(error) => {
                tracing::info!(conversation, %error, "the connection of a chat session is gone");
                revoke(&self.executor.desk, &scope).await;
                Ok(None)
            }
        }
    }

    /// End the agent at `place`, whatever became of its definition. While its
    /// machine cannot be told, returns the place to try again with; the grants
    /// are gone by then.
    pub async fn end(&self, place: &Value) -> Result<Option<Value>> {
        let place = read(place)?;
        if self.stop(&place).await? || self.executor.runners.get(&place.runner_id).await?.is_none() {
            return Ok(None);
        }
        Ok(Some(json!(TalkPlace { scope: String::new(), ..place })))
    }

    /// True when the agent is gone for certain. Its grants are in any case.
    async fn stop(&self, place: &TalkPlace) -> Result<bool> {
        if !place.scope.is_empty() {
            self.executor.desk.grants.revoke_scope(&place.scope).await?;
        }
        match &place.connection_id {
            Some(connection) => Ok(self.executor.hub.close_connection(&place.runner_id, connection).await),
            None => Ok(true),
        }
    }

    /// The agent and its machine as they are now.
    async fn agent(&self, id: &str) -> Result<(AgentDefinition, Runner)> {
        let found = self.executor.agents.get(id).await?;
        let mut agent = found.ok_or_else(|| Error::not_found("agent", id))?;
        if !Self::supports(&agent) {
            return Err(Error::Invalid(format!("agent '{id}' does not run on a connected machine")));
        }
        let runner_id = agent.runner_id.as_deref().unwrap_or_default();
        let runner = self.executor.runners.get(runner_id).await?;
        let runner = runner.ok_or_else(|| Error::Invalid(format!("the machine of agent '{id}' no longer exists")))?;
        agent.acp_agent = acp_agent(&agent, Some(&runner));
        Ok((agent, runner))
    }

    async fn assignment(&self, conversation: &str, agent: AgentDefinition) -> Result<Assignment> {
        let (run_id, desk) = (run_id(conversation), &self.executor.desk);
        let ctx = SetupContext { workspace_run_id: run_id.clone(), is_conversation: true, ..SetupContext::default() };
        let setup = AgentSetup::build(&agent, &ctx, &OutputPolicy::default(), self.executor.sources()).await?;
        let notes = Notes::new(Arc::clone(&desk.runs), &run_id, "chat");
        let task = AgentTask {
            run_id,
            step_id: "chat".into(),
            agent,
            prompt: String::new(),
            system_prompt: setup.system_prompt.clone(),
            mcp_servers: Vec::new(),
            env: Vec::new(),
            resume_from: None,
            options: Object::new(),
        };
        // Also the scope of its grants: a new one each time, as the last ones
        // were revoked.
        let task_id = Uuid::new_v4().simple().to_string();
        let options = LaunchOptions { task_id, setup, ..LaunchOptions::default() };
        Ok(Assignment { task, options, notes, checkpoint: None })
    }
}

/// The person's choice wins over every place a definition can name a model in.
fn choose_model(input: &mut Object, model: &str) {
    input.insert("model".into(), model.into());
    for options in ["acp_config_options", "claude_code_options"] {
        if let Some(options) = input.get_mut(options).and_then(Value::as_object_mut) {
            options.remove("model");
        }
    }
}

#[cfg(test)]
#[path = "conversations_tests.rs"]
mod tests;

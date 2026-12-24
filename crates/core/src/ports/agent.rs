use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use super::Usage;
use crate::model::{AgentDefinition, RunnerWorkspace, RuntimeKind};
use crate::{Object, Result, Value};

/// One piece of work for one agent, independent of where the agent runs.
#[derive(Clone)]
pub struct AgentTask {
    pub run_id: String,
    pub step_id: String,
    pub agent: AgentDefinition,
    /// The user message.
    pub prompt: String,
    pub system_prompt: String,
    /// Per-step settings (`model`, `reasoning_effort`, `env_vars`, …) after
    /// templating and after merging over the agent's own.
    pub options: Object,
    /// MCP servers in ACP `session/new` form, credentials already brokered.
    pub mcp_servers: Vec<Value>,
    pub env: Vec<(String, String)>,
    /// What an earlier attempt left to continue from (session id, directory).
    pub resume_from: Option<Value>,
}

/// Identity only: options, servers and environment carry credentials.
impl std::fmt::Debug for AgentTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentTask")
            .field("run_id", &self.run_id)
            .field("step_id", &self.step_id)
            .field("agent", &self.agent.id)
            .field("env", &self.env.iter().map(|(name, _)| name).collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

/// What an agent produced.
#[derive(Debug, Clone, Default)]
pub struct AgentOutput {
    pub text: String,
    /// Fields of a structured answer, if any.
    pub fields: Object,
    pub usage: Usage,
    pub workspace: Option<RunnerWorkspace>,
}

/// The result of handing a task to a runtime.
#[derive(Debug, Clone)]
pub enum Launched {
    /// The runtime waited for the agent (ACP sessions).
    Finished(AgentOutput),
    /// The agent will call back (`POST /runs/{id}/agent/output`): suspend.
    Detached { agent_url: String },
    /// The agent needs a person's answer; continue with `resume_from`.
    Question { questions: Vec<String>, resume_from: Value },
    /// Nothing can be done before `after`: a machine, a free slot or the agent
    /// itself is waited for. Hold nothing until then, and call
    /// [`AgentRuntime::look`] again. The runtime keeps where it is itself.
    Again { after: Duration },
}

/// Somewhere agents run. Implementations start what is needed, keep it
/// healthy and clean it up; the agent step does not know which one it uses.
/// A model server started by carrier will be another implementation.
#[async_trait]
pub trait AgentRuntime: Send + Sync {
    fn kind(&self) -> RuntimeKind;

    /// Do the work, or start it. [`crate::Error::Exhausted`] when the runtime is
    /// out of quota. Must stop the agent when `cancel` fires.
    async fn launch(&self, task: AgentTask, cancel: CancellationToken) -> Result<Launched>;

    /// Go on with a task that [`Self::launch`] had already, as far as that is
    /// possible without its prompt, tools and credentials: `task` may lack
    /// them. `None` asks for a whole [`Self::launch`]. Cheap, as it is called
    /// every few seconds while a task waits.
    async fn look(&self, task: AgentTask, cancel: CancellationToken) -> Result<Option<Launched>> {
        let _ = (task, cancel);
        Ok(None)
    }

    /// Whether the detached agent of a run still answers.
    async fn is_alive(&self, agent_url: &str) -> bool;

    /// Stop and remove everything started for a run. Idempotent.
    async fn cleanup(&self, run_id: &str) -> Result<()>;

    /// Remove leftovers whose run is gone or expired (volumes, warm pods).
    /// Called by the `maintenance` step of a system workflow.
    async fn collect_garbage(&self) -> Result<u32> {
        Ok(0)
    }
}

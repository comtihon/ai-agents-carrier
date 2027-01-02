//! What an agent is told and given for one step: prompt, MCP servers, tools,
//! credentials.
//!
//! Two phases. [`AgentSetup::build`] decides what the agent may have, while
//! nobody knows yet where it runs. [`AgentSetup::issue`] mints the grants for
//! the pod or machine that got the work and renders the `agent_config` agents
//! read.

pub mod access;
mod capabilities;
mod credentials;
mod issue;
mod prompts;
mod read_only;
mod registry;
mod servers;

use std::collections::BTreeMap;
use std::fmt;

use carrier_core::integrations::{LlmIntegration, McpTransport};
use carrier_core::model::{AgentAddon, AgentDefinition, BrainAccess, WorkflowRef, ADDITIONAL_INSTRUCTIONS};
use carrier_core::ports::SecretSource;
use carrier_core::{Object, Result, Value};
use serde::{Deserialize, Serialize};

pub use issue::{Audience, Issued, IssuedServer};
pub use prompts::Compression;
pub use registry::{CliTimeout, CliTool, Registry, ToolEnv, ToolSpec, WorkspaceHook, BRAIN, DATASOURCES};

use crate::outcome::{result_protocol, OutputPolicy};
use crate::ports::{BrokerAccess, GitHubTokens, GitServers, Grants, SharedMemory};
use access::AccessMap;
use registry::text_option;

/// One entry of a step's `env_vars`.
#[derive(Clone, Deserialize)]
pub struct EnvVar {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub from_config: Option<String>,
    #[serde(default)]
    pub value: Option<Value>,
}

/// Without the value, which may be a secret.
impl fmt::Debug for EnvVar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvVar").field("name", &self.name).finish_non_exhaustive()
    }
}

/// What the workflow adds to the agent's own definition.
#[derive(Debug, Clone, Default)]
pub struct SetupContext {
    pub compression: Option<Compression>,
    pub env_vars: Vec<EnvVar>,
    /// Limits of the use, outermost first.
    pub mcp_access: Vec<AccessMap>,
    /// `owner/name` or `name`; empty = whatever the installation covers.
    pub github_repositories: Vec<String>,
    /// The agent can only read on git hosts, whatever `github_repositories` and
    /// its own definition say. Unlike no repositories, which limits nothing.
    pub github_read_only: bool,
    /// GitHub App that carrier commits an agent's merges with when they bring
    /// workflow files along. Only the broker learns of it, through the grant.
    pub github_fallback_app: Option<String>,
    /// The workflow that names it: the App may be limited to some.
    pub workflow: Option<WorkflowRef>,
    /// Source id → operations a dynamic step grants on top of the add-ons.
    pub data_sources: BTreeMap<String, Vec<String>>,
    pub brain_access: BrainAccess,
    pub brain_write_prefixes: Vec<String>,
    pub team_id: Option<String>,
    /// The team whose brain the agent gets instead of `team_id`'s; empty = the
    /// global one.
    pub brain_team: Option<String>,
    /// The run whose id names the workspace archive: a step continued after a
    /// usage limit keeps the first attempt's.
    pub workspace_run_id: String,
    pub project_id: String,
    /// A person reads the answers: the agent is not told how to report the
    /// result of a task.
    pub is_conversation: bool,
}

/// How an entry authenticates its caller.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Credential {
    #[default]
    None,
    /// The service's own token: never leaves carrier's infrastructure.
    Raw(String),
    Broker,
    DataSources,
    Brain,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct McpServer {
    name: String,
    transport: McpTransport,
    env: BTreeMap<String, String>,
    url: Option<String>,
    command: Vec<String>,
    prestart_http: bool,
    credential: Credential,
    git_credentials: bool,
}

/// A variable for the agent's LLM SDK.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LlmVariable {
    Value(String),
    Grant,
    /// Carrier's LLM proxy for this provider.
    ProxyUrl(String),
}

/// What an agent may have in one step. Holds secrets: never stored or logged.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct AgentSetup {
    pub system_prompt: String,
    pub env_vars: BTreeMap<String, String>,
    pub blocked_commands: Vec<String>,
    model: Value,
    tools: Vec<Object>,
    mcp_servers: Vec<McpServer>,
    /// Without these of `mcp_servers` the agent must not start.
    #[serde(default)]
    required: Vec<String>,
    credentials: BTreeMap<String, LlmVariable>,
    /// The agent's `agent_input`, plus the resolved workspace and LLM.
    pub extra: Object,
    /// Name and default model of the LLM provider `extra` points at.
    #[serde(default)]
    llm: Option<(String, String)>,
    expected_fields: Vec<String>,
    broker: BrokerAccess,
    data_sources: BTreeMap<String, Vec<String>>,
    brain: BrainAccess,
    brain_prefixes: Vec<String>,
    /// See [`SetupContext::brain_team`].
    #[serde(default)]
    brain_team: Option<String>,
}

/// Where the parts of a setup come from.
#[derive(Clone, Copy)]
pub struct Sources<'a> {
    pub registry: &'a Registry,
    pub secrets: &'a dyn SecretSource,
    pub grants: &'a dyn Grants,
    pub github: &'a dyn GitHubTokens,
    pub git: &'a dyn GitServers,
    pub memory: &'a dyn SharedMemory,
}

impl AgentSetup {
    pub async fn build(
        agent: &AgentDefinition,
        ctx: &SetupContext,
        policy: &OutputPolicy,
        from: Sources<'_>,
    ) -> Result<Self> {
        let mut setup = Self {
            model: agent.agent_input.get("model").cloned().unwrap_or_default(),
            extra: extra(agent, ctx, from.registry),
            llm: llm(agent, from.registry).map(|llm| (llm.name.clone(), llm.default_model.clone())),
            expected_fields: policy.fields().map(str::to_owned).collect(),
            ..Self::default()
        };
        let compression = ctx
            .compression
            .or_else(|| agent.agent_input.get("compression_level").and_then(|v| Compression::deserialize(v).ok()));
        let own = text_option(&agent.agent_input, "system_prompt");
        let added = text_option(&agent.agent_input, ADDITIONAL_INSTRUCTIONS).filter(|_| agent.builtin);
        let added = added.map(prompts::additional_instructions);
        let lead = compression.and_then(Compression::instruction).into_iter().chain(own).chain(added.as_deref());
        setup.system_prompt = lead.collect::<Vec<_>>().join("\n\n");
        if !ctx.is_conversation {
            setup.tell(&prompts::output_protocol(policy));
            setup.tell(result_protocol(!setup.expected_fields.is_empty()));
        }
        setup.add_mcp_servers(agent, ctx, from).await?;
        setup.add_data_sources(agent, ctx, from.registry);
        setup.add_brain(agent, ctx, from).await?;
        setup.add_credentials(ctx, from).await?;
        setup.add_tools(agent, ctx, from).await?;
        setup.add_env_vars(agent, ctx, from).await?;
        if ctx.github_read_only {
            setup.tell(prompts::GIT_READ_ONLY);
        }
        setup.system_prompt = setup.system_prompt.trim_start().to_owned();
        Ok(setup)
    }

    fn tell(&mut self, section: &str) {
        self.system_prompt.push_str(section);
    }
}

fn llm<'a>(agent: &AgentDefinition, registry: &'a Registry) -> Option<&'a LlmIntegration> {
    let provider = text_option(&agent.agent_input, "llm_provider").or(registry.llm_provider.as_deref());
    provider.and_then(|name| registry.llm(name))
}

fn extra(agent: &AgentDefinition, ctx: &SetupContext, registry: &Registry) -> Object {
    let mut extra = agent.agent_input.clone();
    if let Some(llm) = llm(agent, registry) {
        extra.insert("llm_base_url".into(), llm.base_url.clone().into());
        extra.insert("llm_api_key_env".into(), llm.api_key_name().into());
    }
    // A conversation keeps its files on the machine.
    for addon in agent.addons.iter().filter(|_| !ctx.is_conversation) {
        if let AgentAddon::S3 { bucket, path, .. } = addon {
            let path = path.replace("{workflow_id}", &ctx.workspace_run_id).replace("{project_id}", &ctx.project_id);
            extra.insert("s3_bucket".into(), bucket.clone().into());
            extra.insert("s3_path".into(), path.into());
        }
    }
    extra
}

#[cfg(test)]
mod tests;

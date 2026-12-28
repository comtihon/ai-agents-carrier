//! What the deployment offers agents: MCP servers, LLMs and command-line
//! tools. Declared in configuration only; no server or tool is known to code.
//!
//! The types here read the JSON of `AGENT_TOOLS`. Secrets are named there and
//! looked up at time of use.

use std::collections::BTreeMap;
use std::fmt;

use carrier_core::integrations::{LlmIntegration, McpIntegration};
use carrier_core::ports::SecretSource;
use carrier_core::{Object, Result, Value};
use serde::{Deserialize, Serialize};

use super::access::Permissions;

/// Granted only by `datasource` add-ons, never by an `mcp` checkbox.
pub const DATASOURCES: &str = "datasources";
/// Granted only by `brain_access`.
pub const BRAIN: &str = "brain";

/// How one variable of a tool is filled. `value` may be a secret.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct ToolEnv {
    pub value: Option<String>,
    pub from_config: Option<String>,
    /// An installation token minted when the agent starts, valid one hour.
    pub github_app: bool,
    pub permissions: Option<Permissions>,
}

impl fmt::Debug for ToolEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolEnv").field("from_config", &self.from_config).finish_non_exhaustive()
    }
}

/// One command-line tool an agent may be granted.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ToolSpec {
    pub label: String,
    pub description: String,
    pub command: Option<String>,
    pub env: BTreeMap<String, ToolEnv>,
    pub bash_match: Option<String>,
    /// Read by the agent, not by carrier.
    pub cli_tools: BTreeMap<String, CliTool>,
    pub workspace_hook: Option<WorkspaceHook>,
}

/// A command line offered to the agent as a tool call.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CliTool {
    pub args: Vec<String>,
    pub required: Vec<String>,
    pub optional: BTreeMap<String, Vec<String>>,
    pub cwd: Option<String>,
    pub requires_files: Vec<String>,
    pub timeout_seconds: CliTimeout<60>,
    pub description: String,
}

/// A command run once per restored repository before the agent starts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceHook {
    pub args: Vec<String>,
    pub requires_files: Vec<String>,
    pub timeout_seconds: CliTimeout<120>,
}

/// Seconds, with a default per use.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CliTimeout<const DEFAULT: u32>(pub u32);

impl<const DEFAULT: u32> Default for CliTimeout<DEFAULT> {
    fn default() -> Self {
        Self(DEFAULT)
    }
}

/// Everything the deployment offers agents.
#[derive(Debug, Clone, Default)]
pub struct Registry {
    pub mcp: Vec<McpIntegration>,
    pub llms: Vec<LlmIntegration>,
    pub tools: BTreeMap<String, ToolSpec>,
    /// `AGENT_FORWARDED_CONFIG_KEYS`: credentials every agent gets, and the
    /// only ones a step's `env_vars` may name. Carrier's own credentials must
    /// already be filtered out.
    pub forwarded_keys: Vec<String>,
    pub llm_provider: Option<String>,
    pub meta_llm_provider: Option<String>,
    pub meta_llm_model: Option<String>,
    /// Whether data sources are offered over MCP (`MCP_DATASOURCES_ENABLED`).
    pub data_sources: bool,
    /// `GBRAIN_WRITE_PREFIXES_ALLOWED`.
    pub brain_prefixes_allowed: Vec<String>,
}

impl Registry {
    pub(super) fn llm(&self, name: &str) -> Option<&LlmIntegration> {
        self.llms.iter().find(|l| l.name.eq_ignore_ascii_case(name))
    }

    /// Variables claimed by some tool: they reach an agent only with it.
    pub(super) fn claimed_by_tools(&self) -> impl Iterator<Item = &str> {
        let envs = self.tools.values().flat_map(|t| &t.env);
        envs.flat_map(|(name, spec)| std::iter::once(name.as_str()).chain(spec.from_config.as_deref()))
    }
}

pub(super) async fn lookup(secrets: &dyn SecretSource, name: &str) -> Result<Option<String>> {
    Ok(secrets.get(name).await?.filter(|v| !v.is_empty()))
}

/// A gbrain write prefix as `a/b/`; `None` when unsafe or too broad.
pub(super) fn brain_prefix(prefix: &str) -> Option<String> {
    let raw = prefix.trim().trim_start_matches('/').trim_end_matches('/');
    let parts: Vec<&str> = raw.split('/').collect();
    let safe = !raw.contains('\\') && parts.len() >= 2 && parts.iter().all(|p| !matches!(*p, "" | "." | ".."));
    safe.then(|| format!("{raw}/"))
}

/// `options[key]` as text, if set.
pub(super) fn text_option<'a>(options: &'a Object, key: &str) -> Option<&'a str> {
    options.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

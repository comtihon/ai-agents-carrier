//! Settings given as JSON documents.

use std::collections::BTreeMap;

use carrier_core::ports::SecretSource;
use carrier_core::Result;
use serde::Deserialize;

use crate::secret::Secret;

fn yes() -> bool {
    true
}

fn any() -> Vec<String> {
    vec!["*".into()]
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiStyle {
    #[default]
    Auto,
    Anthropic,
    OpenAi,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmAuth {
    #[default]
    ApiKey,
    /// A short-lived token of carrier's own Google identity (Vertex AI).
    GoogleAdc,
}

/// An OpenAI- or Anthropic-compatible provider.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LlmIntegration {
    pub name: String,
    pub base_url: String,
    pub default_model: String,
    #[serde(default)]
    api_key_env: Option<String>,
    /// Globs of the models agents may ask the LLM proxy for.
    #[serde(default = "any")]
    pub allowed_models: Vec<String>,
    #[serde(default)]
    api_style: ApiStyle,
    #[serde(default)]
    pub auth: LlmAuth,
}

impl LlmIntegration {
    /// Name of the variable holding the key: `<NAME>_API_KEY` by default.
    pub fn api_key_name(&self) -> String {
        let named = self.api_key_env.clone().filter(|n| !n.is_empty());
        named.unwrap_or_else(|| format!("{}_API_KEY", self.name.to_uppercase().replace('-', "_")))
    }

    /// Never [`ApiStyle::Auto`].
    pub fn api_style(&self) -> ApiStyle {
        match self.api_style {
            ApiStyle::Auto if self.base_url.contains("anthropic.com") => ApiStyle::Anthropic,
            ApiStyle::Auto => ApiStyle::OpenAi,
            style => style,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    #[default]
    StreamableHttp,
    Sse,
    Stdio,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpAuth {
    #[default]
    Bearer,
    /// The endpoint wants no credential.
    None,
    /// An installation token minted per request; always brokered.
    GithubApp,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpUrlFrom {
    #[default]
    Value,
    /// Carrier's own `/mcp/datasources`.
    SelfDatasources,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpBroker {
    /// Through carrier when the server carries a credential.
    #[default]
    Auto,
    Proxy,
    Direct,
}

/// An MCP server agents may be granted.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct McpIntegration {
    pub name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub transport: McpTransport,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub auth: McpAuth,
    #[serde(default)]
    pub api_key: Option<Secret>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// stdio servers.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, Secret>,
    /// Variable of the server to configuration name to copy it from.
    #[serde(default)]
    pub env_from_config: BTreeMap<String, String>,
    /// Whether the agent can re-host a stdio server over HTTP.
    #[serde(default = "yes")]
    pub prestart_http: bool,
    /// False: carrier connects later than at startup.
    #[serde(default = "yes")]
    pub eager_start: bool,
    #[serde(default)]
    pub url_from: McpUrlFrom,
    /// Address for a spawned agent, when it differs from `url`.
    #[serde(default)]
    pub agent_url: Option<String>,
    #[serde(default)]
    pub broker: McpBroker,
    /// Globs of the tools an agent may call. `None`: all.
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    /// GitHub App servers: also hand out read-only clone credentials.
    #[serde(default)]
    pub git_read: bool,
}

impl McpIntegration {
    pub fn git_read_enabled(&self) -> bool {
        self.git_read && self.auth == McpAuth::GithubApp
    }

    fn has_key(&self) -> bool {
        self.api_key.as_ref().is_some_and(|k| !k.expose().is_empty()) || self.api_key_env.is_some()
    }

    pub fn carries_credential(&self) -> bool {
        self.auth == McpAuth::GithubApp
            || (self.transport != McpTransport::Stdio && self.auth == McpAuth::Bearer && self.has_key())
            || !self.env_from_config.is_empty()
    }

    /// Whether agents reach this server only through carrier's MCP proxy.
    pub fn brokered(&self) -> bool {
        match self.broker {
            _ if self.auth == McpAuth::GithubApp => true,
            McpBroker::Proxy => true,
            McpBroker::Direct => false,
            McpBroker::Auto => self.carries_credential(),
        }
    }

    pub fn url_for_agents(&self) -> Option<&str> {
        self.agent_url.as_deref().filter(|u| !u.is_empty()).or(self.url.as_deref())
    }

    /// The bearer token: inlined or by name.
    pub async fn resolve_api_key(&self, secrets: &dyn SecretSource) -> Result<Option<String>> {
        if let Some(key) = self.api_key.as_ref().filter(|k| !k.expose().is_empty()) {
            return Ok(Some(key.expose().to_owned()));
        }
        match self.api_key_env.as_deref().filter(|n| !n.is_empty()) {
            Some(name) => secrets.get(name).await,
            None => Ok(None),
        }
    }

    /// `env` with the values `env_from_config` names; unset ones are left out.
    pub async fn resolve_env(&self, secrets: &dyn SecretSource) -> Result<BTreeMap<String, String>> {
        let mut env: BTreeMap<_, _> = self.env.iter().map(|(k, v)| (k.clone(), v.expose().to_owned())).collect();
        for (variable, name) in &self.env_from_config {
            if let Some(value) = secrets.get(name).await? {
                env.insert(variable.clone(), value);
            }
        }
        Ok(env)
    }

    /// Whether the server could be dialled: it has an address and, if it wants
    /// one, a token.
    pub async fn is_configured(&self, secrets: &dyn SecretSource) -> bool {
        let filled = |text: &Option<String>| text.as_ref().is_some_and(|t| !t.is_empty());
        match (self.transport, self.auth) {
            (McpTransport::Stdio, _) => filled(&self.command),
            (_, McpAuth::Bearer) => {
                filled(&self.url) && self.resolve_api_key(secrets).await.is_ok_and(|key| key.is_some())
            }
            _ => filled(&self.url),
        }
    }
}

/// How one variable of a tool is filled: a literal, the value of a
/// configuration name, or a GitHub installation token minted per step.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct AgentToolEnv {
    pub value: Option<Secret>,
    pub from_config: Option<String>,
    pub github_app: bool,
    /// Narrows the GitHub token: permission name to `read` / `write`.
    pub permissions: Option<BTreeMap<String, String>>,
}

/// A command line offered to the agent as an MCP-style tool. `{name}` in
/// `args` is an argument, `{name|fallback}` one with a default.
#[derive(Debug, Clone, PartialEq, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct AgentToolCli {
    pub args: Vec<String>,
    pub required: Vec<String>,
    /// Arguments appended when the caller gave the named one.
    pub optional: BTreeMap<String, Vec<String>>,
    pub cwd: Option<String>,
    /// Files that must exist under `cwd`.
    pub requires_files: Vec<String>,
    pub timeout_seconds: u64,
    pub description: String,
}

impl Default for AgentToolCli {
    fn default() -> Self {
        Self {
            args: Vec::new(),
            required: Vec::new(),
            optional: BTreeMap::new(),
            cwd: None,
            requires_files: Vec::new(),
            timeout_seconds: 60,
            description: String::new(),
        }
    }
}

/// A command run once per restored repository before the agent starts.
#[derive(Debug, Clone, PartialEq, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct AgentToolHook {
    pub args: Vec<String>,
    pub requires_files: Vec<String>,
    pub timeout_seconds: u64,
}

impl Default for AgentToolHook {
    fn default() -> Self {
        Self { args: Vec::new(), requires_files: Vec::new(), timeout_seconds: 120 }
    }
}

/// A bash-level tool an agent may be granted.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct AgentTool {
    pub label: String,
    pub description: String,
    /// Binary the agent needs on its `PATH`.
    pub command: Option<String>,
    pub env: BTreeMap<String, AgentToolEnv>,
    /// Regex of the bash commands that use this tool.
    pub bash_match: Option<String>,
    pub cli_tools: BTreeMap<String, AgentToolCli>,
    pub workspace_hook: Option<AgentToolHook>,
}

impl AgentTool {
    /// Values of the tool's variables. Unset ones are left out, so the agent
    /// can tell "not configured" from "empty"; `github_app` ones are minted
    /// per step elsewhere.
    pub async fn resolve_env(&self, secrets: &dyn SecretSource) -> Result<BTreeMap<String, String>> {
        let mut env = BTreeMap::new();
        for (variable, spec) in self.env.iter().filter(|(_, s)| !s.github_app) {
            let value = match (&spec.value, &spec.from_config) {
                (Some(value), _) => Some(value.expose().to_owned()),
                (None, Some(name)) => secrets.get(name).await?,
                (None, None) => None,
            };
            env.extend(value.map(|v| (variable.clone(), v)));
        }
        Ok(env)
    }
}

/// The brain of one team, configured like the global one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct BrainTeam {
    pub url: String,
    #[serde(default)]
    pub api_key: Option<Secret>,
    #[serde(default)]
    pub tool_prefix: Option<String>,
    #[serde(default)]
    pub write_namespace: Option<String>,
    #[serde(default)]
    pub timeout_seconds: Option<f64>,
}

/// One of carrier's identities at an OAuth2 authorization server.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ServiceIdentity {
    #[serde(default = "ServiceIdentity::default_name")]
    pub name: String,
    pub token_url: String,
    pub client_id: String,
    /// `aud` of the signed assertion.
    pub audience: String,
    /// Space-separated, passed on as is.
    #[serde(default = "ServiceIdentity::default_scopes")]
    pub scopes: String,
    #[serde(default)]
    pub key_id: Option<String>,
    /// PEM of the RSA key.
    #[serde(default)]
    pub private_key: Option<Secret>,
    /// Name of the variable that holds the PEM instead.
    #[serde(default)]
    pub private_key_env: Option<String>,
}

impl ServiceIdentity {
    pub const DEFAULT: &'static str = "default";

    fn default_name() -> String {
        Self::DEFAULT.into()
    }

    fn default_scopes() -> String {
        "openid".into()
    }
}

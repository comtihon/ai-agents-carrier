//! The MCP servers and language models a deployment declares, as in the JSON
//! of `MCP_INTEGRATIONS` and `LLM_INTEGRATIONS`. The one definition for
//! settings, adapters and agents.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ports::SecretSource;
use crate::secret::Secret;
use crate::Result;

fn yes() -> bool {
    true
}

fn any() -> Vec<String> {
    vec!["*".into()]
}

/// The API an [`LlmIntegration`] speaks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiStyle {
    /// Read from the URL.
    #[default]
    Auto,
    /// Messages API.
    Anthropic,
    /// Chat completions.
    OpenAi,
}

/// How carrier authenticates to an [`LlmIntegration`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmAuth {
    /// The key under [`LlmIntegration::api_key_name`].
    #[default]
    ApiKey,
    /// A short-lived token of carrier's own Google identity (Vertex AI):
    /// agents reach it only through the LLM proxy.
    GoogleAdc,
}

/// An OpenAI- or Anthropic-compatible provider.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LlmIntegration {
    /// What steps name in `llm_provider`; case is ignored.
    pub name: String,
    /// API base.
    pub base_url: String,
    /// Model of a step that names none.
    pub default_model: String,
    /// Variable holding the key; see [`Self::api_key_name`].
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Globs of the models agents may ask the LLM proxy for; empty: all.
    #[serde(default = "any")]
    pub allowed_models: Vec<String>,
    /// As declared; see [`Self::api_style`].
    #[serde(default)]
    pub api_style: ApiStyle,
    /// Authentication.
    #[serde(default)]
    pub auth: LlmAuth,
}

impl LlmIntegration {
    /// Name of the variable holding the key: `<NAME>_API_KEY` by default.
    pub fn api_key_name(&self) -> String {
        let named = self.api_key_env.clone().filter(|n| !n.is_empty());
        named.unwrap_or_else(|| format!("{}_API_KEY", self.name.to_uppercase().replace('-', "_")))
    }

    /// The API it speaks, never [`ApiStyle::Auto`].
    pub fn api_style(&self) -> ApiStyle {
        match self.api_style {
            ApiStyle::Auto if self.base_url.contains("anthropic.com") => ApiStyle::Anthropic,
            ApiStyle::Auto => ApiStyle::OpenAi,
            style => style,
        }
    }
}

/// How an [`McpIntegration`] is reached.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    /// Streamable HTTP.
    #[default]
    StreamableHttp,
    /// HTTP with a separate event stream, which MCP has replaced.
    Sse,
    /// A child process.
    Stdio,
}

impl McpTransport {
    /// As in the declaration.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StreamableHttp => "streamable_http",
            Self::Sse => "sse",
            Self::Stdio => "stdio",
        }
    }
}

/// How carrier authenticates to an [`McpIntegration`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpAuth {
    /// The key as bearer token.
    #[default]
    Bearer,
    /// The endpoint wants no credential.
    None,
    /// An installation token minted per request; always brokered.
    GithubApp,
}

impl McpAuth {
    /// As in the declaration.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::None => "none",
            Self::GithubApp => "github_app",
        }
    }
}

/// Where the address of an [`McpIntegration`] comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpUrlFrom {
    /// [`McpIntegration::url`].
    #[default]
    Value,
    /// Carrier's own `/mcp/datasources`.
    SelfDatasources,
}

/// Whether agents reach an [`McpIntegration`] through carrier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpBroker {
    /// Through carrier when the server carries a credential.
    #[default]
    Auto,
    /// Always through carrier.
    Proxy,
    /// Never, except for GitHub App servers.
    Direct,
}

/// An MCP server agents may be granted.
#[derive(Clone, PartialEq, Deserialize)]
pub struct McpIntegration {
    /// Its name.
    pub name: String,
    /// Off: listed, but nobody can use it.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// How it is reached.
    #[serde(default)]
    pub transport: McpTransport,
    /// Endpoint of an HTTP server.
    #[serde(default)]
    pub url: Option<String>,
    /// How carrier authenticates.
    #[serde(default)]
    pub auth: McpAuth,
    /// The bearer token itself, for local development.
    #[serde(default)]
    pub api_key: Option<Secret>,
    /// Configuration name of the bearer token.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Program of a stdio server.
    #[serde(default)]
    pub command: Option<String>,
    /// Its arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Its variables.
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
    /// Where `url` comes from.
    #[serde(default)]
    pub url_from: McpUrlFrom,
    /// Address for a spawned agent, when it differs from `url`.
    #[serde(default)]
    pub agent_url: Option<String>,
    /// Whether agents reach it through carrier.
    #[serde(default)]
    pub broker: McpBroker,
    /// Globs of the tools an agent may call. `None`: all.
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    /// GitHub App servers: also hand out read-only clone credentials.
    #[serde(default)]
    pub git_read: bool,
}

/// Identity only: arguments and URLs may contain credentials.
impl std::fmt::Debug for McpIntegration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpIntegration")
            .field("name", &self.name)
            .field("enabled", &self.enabled)
            .field("transport", &self.transport)
            .finish_non_exhaustive()
    }
}

impl McpIntegration {
    /// A declaration that gives only a name.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            enabled: true,
            transport: McpTransport::default(),
            url: None,
            auth: McpAuth::default(),
            api_key: None,
            api_key_env: None,
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            env_from_config: BTreeMap::new(),
            prestart_http: true,
            eager_start: true,
            url_from: McpUrlFrom::default(),
            agent_url: None,
            broker: McpBroker::default(),
            allowed_tools: None,
            git_read: false,
        }
    }

    /// Whether it hands out git credentials.
    pub fn git_read_enabled(&self) -> bool {
        self.git_read && self.auth == McpAuth::GithubApp
    }

    fn has_key(&self) -> bool {
        self.api_key.as_ref().is_some_and(|k| !k.expose().is_empty()) || self.api_key_env.is_some()
    }

    /// Whether using it takes a secret of carrier.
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

    /// Whether agents must not reach it around the proxy, even with that off.
    pub fn broker_only(&self) -> bool {
        self.auth == McpAuth::GithubApp || self.broker == McpBroker::Proxy
    }

    /// Whether it has an address or, for stdio, a program.
    pub fn has_target(&self) -> bool {
        let target = if self.transport == McpTransport::Stdio { &self.command } else { &self.url };
        target.as_ref().is_some_and(|t| !t.is_empty())
    }

    /// The endpoint a spawned agent dials.
    pub fn url_for_agents(&self) -> Option<&str> {
        self.agent_url.as_deref().filter(|u| !u.is_empty()).or(self.url.as_deref())
    }

    /// The bearer token: inlined or by name.
    pub async fn resolve_api_key(&self, secrets: &dyn SecretSource) -> Result<Option<String>> {
        if let Some(key) = self.api_key.as_ref().filter(|k| !k.expose().is_empty()) {
            return Ok(Some(key.expose().to_owned()));
        }
        match self.api_key_env.as_deref().filter(|n| !n.is_empty()) {
            Some(name) => Ok(secrets.get(name).await?.filter(|key| !key.is_empty())),
            None => Ok(None),
        }
    }

    /// The variables `env_from_config` names; unset ones are left out.
    pub async fn named_env(&self, secrets: &dyn SecretSource) -> Result<BTreeMap<String, String>> {
        let mut env = BTreeMap::new();
        for (variable, name) in &self.env_from_config {
            let value = secrets.get(name).await?.filter(|value| !value.is_empty());
            env.extend(value.map(|value| (variable.clone(), value)));
        }
        Ok(env)
    }

    /// `env` and [`Self::named_env`], which wins.
    pub async fn resolve_env(&self, secrets: &dyn SecretSource) -> Result<BTreeMap<String, String>> {
        let mut env: BTreeMap<_, _> = self.env.iter().map(|(k, v)| (k.clone(), v.expose().to_owned())).collect();
        env.extend(self.named_env(secrets).await?);
        Ok(env)
    }

    /// Whether the server could be dialled: it has a target and, if it wants
    /// one, a token. Whether the GitHub App works is not checked.
    pub async fn is_configured(&self, secrets: &dyn SecretSource) -> bool {
        let keyless = self.transport == McpTransport::Stdio || self.auth != McpAuth::Bearer;
        self.has_target() && (keyless || self.resolve_api_key(secrets).await.is_ok_and(|key| key.is_some()))
    }
}

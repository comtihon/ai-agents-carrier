//! Settings given as JSON documents.

use std::collections::BTreeMap;

use carrier_core::ports::SecretSource;
use carrier_core::Result;
use serde::Deserialize;

use crate::Secret;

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
    /// Limit of one call.
    #[serde(default)]
    pub timeout_seconds: Option<f64>,
    /// OAuth2 client credentials instead of the API key.
    #[serde(default)]
    pub auth: BrainTeamAuth,
    /// Signs gbrain's wake pushes. Unset: they are refused.
    #[serde(default)]
    pub wake_secret: Option<Secret>,
}

/// How carrier authenticates to a team's brain.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrainAuthType {
    /// [`BrainTeam::api_key`].
    #[default]
    ApiKey,
    /// Short-lived tokens for the client described in [`BrainTeamAuth`].
    ClientCredentials,
}

/// How the client secret reaches the token endpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrainTokenMethod {
    /// HTTP Basic.
    #[default]
    ClientSecretBasic,
    /// In the form.
    ClientSecretPost,
}

/// `auth` of a [`BrainTeam`]. All but `type` matters for
/// [`BrainAuthType::ClientCredentials`] only.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct BrainTeamAuth {
    #[serde(rename = "type")]
    pub kind: BrainAuthType,
    pub token_url: String,
    pub client_id: String,
    pub client_secret: Option<Secret>,
    /// Separated by spaces. Empty: the client's default.
    pub scope: String,
    pub auth_method: BrainTokenMethod,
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

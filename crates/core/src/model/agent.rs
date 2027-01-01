use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{BrainAccess, Document, ItemSource, Ownership};
use crate::Object;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    /// A process on carrier's host.
    #[default]
    Local,
    Docker,
    K8s,
    /// A standalone agent on a machine connected with acp-web-proxy.
    Runner,
    /// The next available member of a runtime pool.
    Pool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentProtocol {
    #[default]
    HttpPoll,
    Acp,
}

/// `true` (the integration's full ceiling), `false`, or an access level that
/// narrows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServerSetting {
    Enabled(bool),
    Access(Object),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentAddon {
    Mcp {
        #[serde(default)]
        hidden: bool,
        #[serde(default)]
        servers: BTreeMap<String, ServerSetting>,
    },
    S3 {
        #[serde(default)]
        hidden: bool,
        #[serde(default)]
        bucket: String,
        #[serde(default)]
        path: String,
    },
    Tools {
        #[serde(default)]
        hidden: bool,
        #[serde(default)]
        tools: BTreeMap<String, bool>,
    },
    /// An empty `allowed_operations` grants nothing.
    Datasource {
        #[serde(default)]
        hidden: bool,
        #[serde(default)]
        source_id: String,
        #[serde(default)]
        allowed_operations: Vec<String>,
    },
}

/// How far an agent reaches into the repositories it works on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitAccess {
    /// Reads code, change requests and checks, and changes nothing.
    Read,
    /// Writes files as well, and nothing else.
    Write,
}

/// What an agent can do without a tool server being named: carrier finds the
/// one of the integration that is configured.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitAccess>,
}

impl Capabilities {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentDefinition {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub default_runtime: RuntimeKind,
    #[serde(default)]
    pub runner_id: Option<String>,
    #[serde(default)]
    pub pool_id: Option<String>,
    /// Runtime configuration sent to the agent: `system_prompt`, `model`, …
    #[serde(default)]
    pub agent_input: Object,
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default = "AgentDefinition::default_health_timeout")]
    pub health_timeout: u64,
    #[serde(default)]
    pub helm_chart: Option<String>,
    #[serde(default)]
    pub helm_values: Object,
    #[serde(default)]
    pub addons: Vec<AgentAddon>,
    #[serde(default)]
    pub protocol: AgentProtocol,
    #[serde(default)]
    pub acp_agent: Option<String>,
    #[serde(default)]
    pub brain_access: BrainAccess,
    #[serde(default)]
    pub max_concurrency: Option<u32>,
    /// Comes with carrier; see [`Self::is_configurable`].
    #[serde(default)]
    pub builtin: bool,
    /// Only carrier sets it.
    #[serde(default, skip_serializing_if = "Capabilities::is_empty")]
    pub capabilities: Capabilities,
    /// What the agent is good for (`coder`, `reviewer`, `researcher`, …). A
    /// workflow may ask for a role instead of naming an agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
    /// `integration:<name>` when an integration shipped it. Only carrier sets
    /// it; see [`Self::is_shipped`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_by: Option<String>,
    #[serde(default)]
    pub source: Option<ItemSource>,
    #[serde(flatten)]
    pub ownership: Ownership,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

impl AgentDefinition {
    const fn default_health_timeout() -> u64 {
        300
    }

    /// Whether it came with an integration or with carrier. Such an agent does
    /// a job only when nobody made one for it.
    pub fn is_shipped(&self) -> bool {
        self.builtin || self.managed_by.is_some()
    }
}

impl Document for AgentDefinition {
    const COLLECTION: &'static str = "agent_definitions";
    const KIND: &'static str = "agent";
    fn id(&self) -> &str {
        &self.id
    }
}

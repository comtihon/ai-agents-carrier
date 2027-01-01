//! What running agents needs from other parts of carrier.

use std::collections::BTreeMap;

use async_trait::async_trait;
use carrier_core::model::{BrainAccess, Caller, GitAccess, Standing};
use carrier_core::{json, Object, Result, Value};
use serde::{Deserialize, Serialize};

use crate::model::Runner;
use crate::setup::access::{AccessLimit, Permissions};

/// Who may present a grant (its `cnf` claim).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Binding {
    /// Whoever holds it.
    #[default]
    Bearer,
    Pod {
        namespace: String,
        release: String,
    },
    /// The machine with this device key; without one nobody can prove to be it.
    Runner {
        runner_id: String,
        thumbprint: Option<String>,
    },
}

impl Binding {
    /// The claim; `None` for a bearer grant.
    pub fn claim(&self) -> Option<Value> {
        match self {
            Self::Bearer => None,
            Self::Pod { namespace, release } => {
                Some(json!({ "kind": "pod", "namespace": namespace, "release": release }))
            }
            Self::Runner { runner_id, thumbprint } => {
                let runners: Object = thumbprint.iter().map(|t| (runner_id.clone(), json!(t))).collect();
                Some(json!({ "kind": "runner", "runners": runners }))
            }
        }
    }
}

/// The one use of an agent a grant is made for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GrantScope {
    pub run_id: String,
    pub step_id: String,
    /// The attempt's task key; revoked when the attempt is over.
    pub scope: String,
    pub agent_id: String,
    pub workflow_id: String,
    pub team_id: Option<String>,
    pub binding: Binding,
}

/// What a broker grant allows, as its claims carry it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BrokerAccess {
    /// MCP server → tool globs of the integration's ceiling.
    pub mcp: BTreeMap<String, Vec<String>>,
    /// Further glob layers; a tool must match every one.
    pub mcp_layers: BTreeMap<String, Vec<Vec<String>>>,
    /// `repositories`, `permissions`, `git_read` per server.
    pub mcp_opts: BTreeMap<String, Object>,
    /// LLM provider → model globs.
    pub llm: BTreeMap<String, Vec<String>>,
}

/// Mints the scoped capabilities agents get instead of credentials.
/// `Ok(None)`: no signing key is configured.
#[async_trait]
pub trait Grants: Send + Sync {
    /// Whether agents reach credentialed services through carrier's proxies.
    fn broker_active(&self) -> bool;
    async fn broker(&self, scope: &GrantScope, access: &BrokerAccess) -> Result<String>;
    /// Source id → operations.
    async fn data_sources(
        &self,
        scope: &GrantScope,
        operations: &BTreeMap<String, Vec<String>>,
    ) -> Result<Option<String>>;
    async fn brain(&self, scope: &GrantScope, access: BrainAccess, write_prefixes: &[String])
        -> Result<Option<String>>;
    /// Authenticates an HTTP agent on `/runs/{id}/agent/*`.
    async fn callback(&self, scope: &GrantScope) -> Result<Option<String>>;
    /// The attempt is over: its broker grant stops working now, not at `exp`.
    async fn revoke_scope(&self, scope: &str) -> Result<()>;
    async fn revoke_run(&self, run_id: &str) -> Result<()>;
}

/// GitHub App installation tokens.
#[async_trait]
pub trait GitHubTokens: Send + Sync {
    /// `Ok(None)`: no usable GitHub App. `None` repositories / permissions:
    /// all the installation has.
    async fn token(&self, repositories: Option<&[String]>, permissions: Option<&Permissions>)
        -> Result<Option<String>>;
}

/// The tool server agents reach repositories through.
#[derive(Debug, Clone, PartialEq)]
pub struct GitServer {
    /// Of the MCP server.
    pub name: String,
    /// What an agent with the access asked for may do there.
    pub access: AccessLimit,
}

/// The git integration of the deployment, whichever it is.
#[async_trait]
pub trait GitServers: Send + Sync {
    /// `None`: no git integration is configured.
    async fn server(&self, access: GitAccess) -> Result<Option<GitServer>>;
}

/// The shared company memory (gbrain).
#[async_trait]
pub trait SharedMemory: Send + Sync {
    /// The namespace agents of this team's workflows write under; `None` when
    /// shared memory is off.
    async fn namespace(&self, team_id: Option<&str>) -> Result<Option<String>>;
}

/// Who may see and change machines, pools and agents. Permissions
/// ([`Caller::require`]) are checked separately.
pub trait Visibility: Send + Sync {
    fn can_see(&self, caller: &Caller, item: Standing<'_>) -> bool;
    fn can_edit(&self, caller: &Caller, item: Standing<'_>) -> bool;
    /// Delete it, or hand out access to it.
    fn can_manage(&self, caller: &Caller, item: Standing<'_>) -> bool;
    /// [`Self::can_manage`], or an administrator of the team it is shared with.
    fn can_change_visibility(&self, caller: &Caller, item: Standing<'_>) -> bool;
}

/// A machine's public key, reduced to its public members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceKey {
    pub jwk: BTreeMap<String, String>,
    /// RFC 7638.
    pub thumbprint: String,
}

/// A request signed with a device key.
#[derive(Clone, Copy)]
pub struct SignedRequest<'a> {
    pub proof: &'a str,
    /// The bearer token sent along.
    pub token: &'a str,
    pub method: &'a str,
    /// What the machine addressed.
    pub url: &'a str,
}

/// Checks the keys machines prove themselves with.
#[async_trait]
pub trait DeviceKeys: Send + Sync {
    /// Anything but a public P-256 key is refused.
    fn parse(&self, jwk: &Object) -> Result<DeviceKey>;
    /// Whether the key with `thumbprint` signed this request, once.
    async fn verify(&self, request: &SignedRequest<'_>, thumbprint: &str) -> Result<()>;
}

/// Machines a definition repository lists by their device key.
#[async_trait]
pub trait KnownMachines: Send + Sync {
    /// The runner as the repository describes it: id, name, labels, limits,
    /// source, ownership and `approved_by`.
    async fn find(&self, thumbprint: &str) -> Result<Option<Runner>>;
}

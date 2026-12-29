use std::collections::BTreeMap;

use carrier_core::model::{Document, ItemSource, Owned, Ownership, ResourceKind};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::quota::is_zero;
use crate::limits::meters::QuotaMeter;
use crate::limits::{LimitKind, UsageLimit};

/// An agent on a machine that ran out of quota.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentLimit {
    /// `None`: the agent did not say.
    pub until: Option<DateTime<Utc>>,
    pub kind: String,
    pub message: String,
    pub updated_at: Option<DateTime<Utc>>,
}

impl AgentLimit {
    pub fn of(limit: &UsageLimit, now: DateTime<Utc>) -> Self {
        let kind = match limit.kind {
            LimitKind::UsageLimit => "usage_limit",
            LimitKind::RateLimited => "rate_limited",
            LimitKind::CreditsExhausted => "quota_exhausted",
        };
        Self { until: limit.resets_at, kind: kind.into(), message: limit.message.clone(), updated_at: Some(now) }
    }
}

/// Whether the account an agent works with is signed in on the machine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignedIn {
    Yes,
    No,
    /// Not reported, or the machine cannot tell.
    #[default]
    Unknown,
}

/// What a machine last said about the login of one of its agents.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentAuth {
    pub signed_in: SignedIn,
    pub checked_at: Option<DateTime<Utc>>,
}

/// A release of acp-web-proxy, pinned to the commit its tag names.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProxyRef {
    #[serde(rename = "ref")]
    pub tag: String,
    pub sha: String,
    #[serde(default)]
    pub set_by: Option<String>,
    #[serde(default)]
    pub set_at: Option<DateTime<Utc>>,
}

/// What the machine's own configuration allows; carrier cannot change it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateSettings {
    pub mode: String,
    pub source: String,
    /// Started by the proxy's supervisor, which is what applies an update.
    pub supervised: bool,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self { mode: "carrier".into(), source: String::new(), supervised: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    Requested,
    Accepted,
    Waiting,
    Installing,
    Restarting,
    Done,
    Failed,
    Refused,
    Unsupported,
}

/// The last known state of an update carrier asked for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub state: UpdateState,
    #[serde(default, rename = "ref")]
    pub tag: Option<String>,
    #[serde(default)]
    pub sha: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
    /// The commit the machine ran when carrier asked.
    #[serde(default)]
    pub from_commit: Option<String>,
}

const fn yes() -> bool {
    true
}

/// A machine connected with acp-web-proxy. Whoever approved it owns it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Runner {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub tz: Option<String>,
    #[serde(default)]
    pub version: String,
    /// Git commit of the proxy build; empty when it reports none.
    #[serde(default)]
    pub commit: String,
    /// ACP agents the machine offers, by its own names.
    #[serde(default)]
    pub agents: Vec<String>,
    #[serde(default)]
    pub default_agent: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// The release this machine should run; `None` = the default one.
    #[serde(default)]
    pub desired_proxy: Option<ProxyRef>,
    /// Follow the default release.
    #[serde(default = "yes")]
    pub proxy_auto_update: bool,
    #[serde(default)]
    pub updates: Option<UpdateSettings>,
    #[serde(default)]
    pub update_status: Option<UpdateStatus>,
    /// SHA-256 of the credential's secret; never leaves carrier.
    #[serde(default)]
    pub secret_hash: String,
    /// The public P-256 JWK the machine signs broker requests with.
    #[serde(default)]
    pub device_key: Option<BTreeMap<String, String>>,
    /// Its RFC 7638 thumbprint.
    #[serde(default)]
    pub device_key_thumbprint: Option<String>,
    #[serde(default)]
    pub approved_by: Option<String>,
    #[serde(default)]
    pub approved_by_name: Option<String>,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_seen: Option<DateTime<Utc>>,
    #[serde(default)]
    pub connected_at: Option<DateTime<Utc>>,
    /// Restarts of the machine's proxy that cost an agent its work.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub restarts_while_working: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_restart_while_working: Option<DateTime<Utc>>,
    /// The carrier replica that has the machine's control socket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected_to: Option<String>,
    /// Usage limits by agent.
    #[serde(default)]
    pub limits: BTreeMap<String, AgentLimit>,
    /// Logins by agent; empty for a proxy that does not report them.
    #[serde(default)]
    pub agent_auth: BTreeMap<String, AgentAuth>,
    /// What agents last said about the quota of their accounts.
    #[serde(default)]
    pub quota: BTreeMap<String, Vec<QuotaMeter>>,
    /// Most runs of an agent at once; more queue.
    #[serde(default)]
    pub agent_concurrency: BTreeMap<String, u32>,
    #[serde(default)]
    pub source: Option<ItemSource>,
    #[serde(flatten)]
    pub ownership: Ownership,
}

impl Runner {
    /// The usage limit `agent` is in now.
    pub fn active_limit(&self, agent: &str, now: DateTime<Utc>) -> Option<&AgentLimit> {
        self.limits.get(agent).filter(|l| l.until.is_none_or(|until| until > now))
    }

    /// What is known about the login of every agent the machine offers.
    pub fn logins(&self) -> BTreeMap<&str, AgentAuth> {
        let known = |name: &String| self.agent_auth.get(name).cloned().unwrap_or_default();
        self.agents.iter().map(|name| (name.as_str(), known(name))).collect()
    }

    /// Take over what the machine says about its logins. The next account is
    /// another one: nothing is known about its quota.
    pub fn set_logins(&mut self, logins: BTreeMap<String, AgentAuth>) {
        self.agent_auth = logins;
        let auth = &self.agent_auth;
        self.quota.retain(|agent, _| auth.get(agent).is_none_or(|auth| auth.signed_in != SignedIn::No));
    }

    /// Whether `agent` is known to be signed out.
    pub fn is_signed_out(&self, agent: &str) -> bool {
        self.agent_auth.get(agent).is_some_and(|auth| auth.signed_in == SignedIn::No)
    }

    /// The quota windows of `agent` that are not over yet.
    pub fn current_quota(&self, agent: &str, now: DateTime<Utc>) -> Vec<&QuotaMeter> {
        self.quota.get(agent).into_iter().flatten().filter(|meter| meter.is_current(now)).collect()
    }

    /// Name to show.
    pub fn title(&self) -> &str {
        [&self.name, &self.hostname, &self.id].into_iter().find(|s| !s.is_empty()).map_or("", String::as_str)
    }
}

impl Document for Runner {
    const COLLECTION: &'static str = "acp_runners";
    const KIND: &'static str = "runner";
    fn id(&self) -> &str {
        &self.id
    }
}

impl Owned for Runner {
    const RESOURCE: ResourceKind = ResourceKind::Runner;
    fn ownership(&self) -> &Ownership {
        &self.ownership
    }
    fn ownership_mut(&mut self) -> &mut Ownership {
        &mut self.ownership
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn stamp(&mut self, stored: Option<&Self>, now: DateTime<Utc>) {
        self.created_at = stored.map_or(Some(now), |s| s.created_at);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnrollmentStatus {
    #[default]
    Pending,
    Approved,
    Denied,
    /// The credential was handed out.
    Consumed,
}

/// A machine asking to be connected.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunnerEnrollment {
    pub id: String,
    pub code_hash: String,
    pub poll_token_hash: String,
    #[serde(default)]
    pub status: EnrollmentStatus,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub tz: Option<String>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub agents: Vec<String>,
    #[serde(default)]
    pub default_agent: Option<String>,
    #[serde(default)]
    pub request_ip: Option<String>,
    #[serde(default)]
    pub device_key: Option<BTreeMap<String, String>>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// Set on approval: the machine the poll hands a credential out for.
    #[serde(default)]
    pub runner_id: Option<String>,
    #[serde(default)]
    pub decided_by: Option<String>,
    #[serde(default)]
    pub decided_by_name: Option<String>,
}

impl Document for RunnerEnrollment {
    const COLLECTION: &'static str = "acp_runner_enrollments";
    const KIND: &'static str = "runner enrollment";
    fn id(&self) -> &str {
        &self.id
    }
}

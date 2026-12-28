use std::fmt;

use carrier_core::model::{Caller, Document};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Another program that uses carrier with a credential of its own. It may
/// start the workflows and use the agents listed here, and nothing else.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectedApp {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub name: String,
    /// Where its people reach it, as it said.
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub workflows: Vec<String>,
    /// The first one is what its workflows name.
    #[serde(default)]
    pub agents: Vec<String>,
    /// What was made for the app and goes with it.
    #[serde(default)]
    pub made_workflows: Vec<String>,
    #[serde(default)]
    pub made_agents: Vec<String>,
    /// Empty: it has not fetched its credential yet.
    #[serde(default)]
    pub secret_hash: String,
    /// Works until the app has used the one that replaced it.
    #[serde(default)]
    pub previous_secret_hash: Option<String>,
    /// Of a connection key nobody has redeemed.
    #[serde(default)]
    pub key_hash: Option<String>,
    #[serde(default)]
    pub key_expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default)]
    pub owner_name: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub last_seen: Option<DateTime<Utc>>,
}

impl fmt::Debug for ConnectedApp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectedApp").field("id", &self.id).field("kind", &self.kind).finish_non_exhaustive()
    }
}

impl Document for ConnectedApp {
    const COLLECTION: &'static str = "connected_apps";
    const KIND: &'static str = "connected app";
    fn id(&self) -> &str {
        &self.id
    }
}

impl ConnectedApp {
    /// Whoever connected it, and super admins.
    pub fn is_managed_by(&self, caller: &Caller) -> bool {
        match caller {
            Caller::System => true,
            Caller::ApiKey { .. } => false,
            Caller::User { subject, .. } => {
                subject.is_super_admin || (!subject.id.is_empty() && self.owner_id.as_ref() == Some(&subject.id))
            }
        }
    }
}

/// An app that waits for somebody to approve it. Kept only as long as it may
/// wait.
#[derive(Clone, Serialize, Deserialize)]
pub struct ConnectRequest {
    pub code_hash: String,
    pub poll_hash: String,
    pub about: About,
    pub ip: Option<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// `None` = nobody decided.
    pub decision: Option<Decision>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Denied,
    /// The id of the app.
    Approved(String),
}

/// What an app says about itself.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct About {
    pub kind: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub version: String,
}

//! What autoclean remembers.

use std::collections::BTreeMap;

use carrier_core::model::Document;
use carrier_core::Value;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What can be cleaned, and pinned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Script,
    Agent,
    Run,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Script => "script",
            Self::Agent => "agent",
            Self::Run => "run",
        }
    }

    pub fn key(self, id: &str) -> String {
        format!("{}:{id}", self.label())
    }
}

macro_rules! document {
    ($type:ty, $collection:literal, $kind:literal) => {
        impl Document for $type {
            const COLLECTION: &'static str = $collection;
            const KIND: &'static str = $kind;
            fn id(&self) -> &str {
                &self.id
            }
        }
    };
}

/// "Never clean this."
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pin {
    /// `kind:id`.
    #[serde(alias = "_id")]
    pub id: String,
    pub kind: Kind,
    pub item_id: String,
    #[serde(default)]
    pub by: Option<String>,
    pub at: DateTime<Utc>,
}

document!(Pin, "autoclean_pins", "autoclean pin");

/// A cleaned script or agent, whole, until it is deleted for good.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trashed {
    #[serde(alias = "_id")]
    pub id: String,
    pub kind: Kind,
    pub item_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub reason: String,
    /// The definition as JSON text: a store may change what it knows as a
    /// date or a number.
    pub item: String,
    pub deleted_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

document!(Trashed, "autoclean_trash", "trash entry");

/// One thing a pass deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cleaned {
    pub kind: Kind,
    pub id: String,
    pub name: String,
    pub reason: String,
}

/// What one pass did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogEntry {
    #[serde(alias = "_id")]
    pub id: String,
    pub at: DateTime<Utc>,
    #[serde(default)]
    pub scripts: u32,
    #[serde(default)]
    pub agents: u32,
    #[serde(default)]
    pub runs: u32,
    /// Runs by workflow.
    #[serde(default)]
    pub runs_by_workflow: BTreeMap<String, u32>,
    /// Scripts and agents.
    #[serde(default)]
    pub items: Vec<Cleaned>,
    #[serde(default)]
    pub errors: Vec<String>,
    /// The rules it followed.
    #[serde(default)]
    pub settings: Value,
}

document!(LogEntry, "autoclean_log", "autoclean log entry");

use carrier_core::model::{Document, ItemSource, Owned, Ownership, ResourceKind};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PoolMember {
    pub agent_id: String,
    /// Always the agent's owner.
    #[serde(default)]
    pub added_by: Option<String>,
    #[serde(default)]
    pub added_by_name: Option<String>,
    #[serde(default)]
    pub added_at: Option<DateTime<Utc>>,
}

/// A set of runner agents that agents with `default_runtime: pool` run on.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RuntimePool {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// Changed by the membership use cases only.
    #[serde(default)]
    pub members: Vec<PoolMember>,
    /// Round-robin position.
    #[serde(default)]
    pub cursor: u64,
    #[serde(default)]
    pub source: Option<ItemSource>,
    #[serde(flatten)]
    pub ownership: Ownership,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

impl RuntimePool {
    pub fn has(&self, agent_id: &str) -> bool {
        self.members.iter().any(|m| m.agent_id == agent_id)
    }

    pub fn title(&self) -> &str {
        if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        }
    }
}

impl Document for RuntimePool {
    const COLLECTION: &'static str = "acp_runtime_pools";
    const KIND: &'static str = "runtime pool";
    fn id(&self) -> &str {
        &self.id
    }
}

impl Owned for RuntimePool {
    const RESOURCE: ResourceKind = ResourceKind::Pool;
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
        self.updated_at = Some(now);
    }
}

/// Which member of a pool a run uses. Stored as `{pool}:{run}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolAssignment {
    pub id: String,
    pub pool_id: String,
    pub run_id: String,
    pub agent_id: String,
    pub assigned_at: DateTime<Utc>,
    /// Members the run moved away from.
    #[serde(default)]
    pub previous: Vec<String>,
}

impl PoolAssignment {
    pub fn key(pool_id: &str, run_id: &str) -> String {
        format!("{pool_id}:{run_id}")
    }

    pub fn new(pool_id: &str, run_id: &str, agent_id: &str) -> Self {
        Self {
            id: Self::key(pool_id, run_id),
            pool_id: pool_id.into(),
            run_id: run_id.into(),
            agent_id: agent_id.into(),
            assigned_at: Utc::now(),
            previous: Vec::new(),
        }
    }
}

impl Document for PoolAssignment {
    const COLLECTION: &'static str = "acp_runtime_pool_assignments";
    const KIND: &'static str = "pool assignment";
    fn id(&self) -> &str {
        &self.id
    }
}

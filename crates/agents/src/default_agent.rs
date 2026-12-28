//! The built-in general-purpose agent, `carrier-default`.
//!
//! It names no provider and no model, so it runs wherever it is placed. A
//! dynamic step uses it when no other agent fits a job.

use std::sync::Arc;

use carrier_core::model::{AgentDefinition, Visibility};
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Result};
use chrono::Utc;

use crate::model::{edit_or_insert, Runner};
use crate::pools::{Reach, RuntimePools};
use crate::runners::RunnerHub;
use crate::usage::RuntimeSelection;

pub const DEFAULT_AGENT_ID: &str = "carrier-default";

const SYSTEM_PROMPT: &str = "You are a general-purpose agent. You get one task at a time: do it fully and carefully \
    with the tools you have, check your own work, and report what you did and what you found. If the task cannot be \
    done with what you have, say exactly what is missing instead of guessing. Never invent results, and never write \
    secrets, credentials or personal data anywhere they were not already.\n";

fn definition() -> Result<AgentDefinition> {
    let agent = json!({
        "id": DEFAULT_AGENT_ID,
        "name": "Default agent",
        "description": "Built-in general-purpose agent, not tied to a provider or model. Used when no other agent \
            fits a job; runs on the workflow owner's runtime.",
        "default_runtime": "local",
        "agent_input": { "system_prompt": SYSTEM_PROMPT },
        "builtin": true,
        "visibility": Visibility::Public,
    });
    serde_json::from_value(agent).map_err(Error::internal)
}

/// Create the built-in agent, or put it back as defined here; call at startup.
/// Its concurrency limit is the one thing a deployment may change.
pub async fn ensure_default_agent(agents: &dyn Repository<AgentDefinition>) -> Result<()> {
    let wanted = definition()?;
    let now = Utc::now();
    let new = || AgentDefinition { created_at: Some(now), ..wanted.clone() };
    let mut written = true;
    edit_or_insert(agents, DEFAULT_AGENT_ID, new, |stored| {
        let mut wanted = wanted.clone();
        wanted.max_concurrency = stored.max_concurrency;
        wanted.created_at = stored.created_at;
        wanted.updated_at = stored.updated_at;
        wanted.ownership.grants.clone_from(&stored.ownership.grants);
        written = json!(wanted) != json!(stored) || stored.updated_at.is_none();
        if written {
            *stored = AgentDefinition { created_at: wanted.created_at.or(Some(now)), updated_at: Some(now), ..wanted };
        }
        written
    })
    .await?;
    if written {
        tracing::info!("built-in agent '{DEFAULT_AGENT_ID}' written");
    }
    Ok(())
}

/// Finds a runtime for agents that have none of their own.
#[derive(Clone)]
pub struct OwnerRuntimes {
    pub runners: Arc<dyn Repository<Runner>>,
    pub hub: Arc<RunnerHub>,
    pub pools: Arc<RuntimePools>,
}

impl OwnerRuntimes {
    /// Where the default agent runs for a workflow of `owner_id`: their first
    /// connected machine, else their first pool with a connected member, else
    /// carrier itself. Agents known to be signed out are passed over; when
    /// there are no others, the first of them is taken, and its step says that
    /// somebody has to sign in.
    pub async fn of(&self, owner_id: Option<&str>) -> Result<RuntimeSelection> {
        let Some(owner_id) = owner_id.filter(|id| !id.is_empty()) else { return Ok(RuntimeSelection::Default) };
        let mut runners = self.runners.list().await?;
        runners.retain(|r| r.ownership.owner_id.as_deref() == Some(owner_id) && self.hub.is_here(&r.id));
        runners.sort_by(|a, b| a.id.cmp(&b.id));
        let mut signed_out = None;
        for runner in runners {
            let Some(agent) = runner.default_agent.clone().or_else(|| runner.agents.first().cloned()) else { continue };
            let is_out = runner.is_signed_out(&agent);
            let here = RuntimeSelection::Runner { runner_id: runner.id, acp_agent: Some(agent) };
            if !is_out {
                return Ok(here);
            }
            signed_out.get_or_insert(here);
        }
        for pool in self.pools.owned_by(owner_id).await? {
            match self.pools.reach(&pool).await? {
                Reach::Ready => return Ok(RuntimeSelection::Pool { pool_id: pool.id }),
                Reach::SignedOut => _ = signed_out.get_or_insert(RuntimeSelection::Pool { pool_id: pool.id }),
                Reach::Nobody => {}
            }
        }
        Ok(signed_out.unwrap_or(RuntimeSelection::Default))
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use carrier_core::ports::Versioned;
    use carrier_core::{Object, Value};
    use carrier_store::memory::{MemoryRepository, MemoryStore};

    use super::*;

    /// Somebody saves the agent right after it was read, once.
    struct Busy {
        stored: MemoryRepository<AgentDefinition>,
        save: std::sync::Mutex<Option<AgentDefinition>>,
    }

    #[async_trait]
    impl Repository<AgentDefinition> for Busy {
        async fn get(&self, id: &str) -> Result<Option<AgentDefinition>> {
            Ok(self.get_versioned(id).await?.map(|found| found.item))
        }
        async fn list(&self) -> Result<Vec<AgentDefinition>> {
            self.stored.list().await
        }
        async fn find(&self, filter: Object) -> Result<Vec<AgentDefinition>> {
            self.stored.find(filter).await
        }
        async fn insert(&self, item: &AgentDefinition) -> Result<()> {
            self.stored.insert(item).await
        }
        async fn put(&self, item: &AgentDefinition) -> Result<()> {
            self.stored.put(item).await
        }
        async fn replace_if(&self, item: &AgentDefinition, field: &str, expected: &Value) -> Result<bool> {
            self.stored.replace_if(item, field, expected).await
        }
        async fn delete(&self, id: &str) -> Result<bool> {
            self.stored.delete(id).await
        }
        async fn get_versioned(&self, id: &str) -> Result<Option<Versioned<AgentDefinition>>> {
            let found = self.stored.get_versioned(id).await?;
            let save = self.save.lock().unwrap().take();
            if let Some(save) = save {
                self.stored.put(&save).await?;
            }
            Ok(found)
        }
        async fn replace_version(&self, item: &AgentDefinition, version: &Value) -> Result<bool> {
            self.stored.replace_version(item, version).await
        }
    }

    #[tokio::test]
    async fn a_save_at_the_same_time_is_kept() {
        let grants = json!([{ "id": "g", "grantee_type": "user", "grantee_id": "u" }]);
        let mut outdated = json!(definition().unwrap());
        outdated["name"] = "Old name".into();
        outdated["grants"] = grants;
        let outdated: AgentDefinition = serde_json::from_value(outdated).unwrap();
        assert_eq!(outdated.ownership.grants.len(), 1);
        // The grant is revoked and a limit set.
        let mut saved = outdated.clone();
        saved.ownership.grants.clear();
        saved.max_concurrency = Some(3);
        for before in [Some(outdated), None] {
            let stored = MemoryStore::new().repository::<AgentDefinition>();
            if let Some(before) = before {
                stored.put(&before).await.unwrap();
            }
            let agents = Busy { stored, save: Some(saved.clone()).into() };
            ensure_default_agent(&agents).await.unwrap();
            let agent = agents.stored.get(DEFAULT_AGENT_ID).await.unwrap().unwrap();
            assert_eq!((agent.name.as_str(), agent.max_concurrency), ("Default agent", Some(3)));
            assert!(agent.ownership.grants.is_empty());
        }
    }
}

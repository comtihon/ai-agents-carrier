//! The step from one queue per runtime to one for the agent and one for the
//! runtime.
//!
//! Before, a step on a machine took one slot, under the lowest of the
//! machine's own limit and those of all agent definitions that use the same
//! agent there. With separate queues the definitions limit only themselves, so
//! that lowest value is written to the machine, once. Nothing runs more in
//! parallel afterwards, and older versions that still work compute the same.

use std::collections::BTreeMap;
use std::sync::Arc;

use carrier_core::model::AgentDefinition;
use carrier_core::ports::{KeyValueStore, Repository};
use carrier_core::{json, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{is_bounded_by_agents, limit_of, lowest_limits, users_of, LimitKey};
use crate::model::{edit, Runner};

/// Key-value namespace of upgrades that are done.
const DONE: &str = "upgrades";
const NAME: &str = "separate_runtime_limits";
/// Key-value namespace of what was copied, by limit key.
const COPIED: &str = "copied_runtime_limits";

/// Where the limit of a runtime was copied from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Copied {
    pub limit: u32,
    /// The definitions that had this limit.
    pub agent_ids: Vec<String>,
    pub at: DateTime<Utc>,
}

/// What [`SeparateLimits`] copied.
#[derive(Clone)]
pub struct CopiedLimits(pub Arc<dyn KeyValueStore>);

impl CopiedLimits {
    /// `None` when `limit` is not the one that was copied: somebody has
    /// changed it since.
    pub(super) async fn of(&self, key: &LimitKey, limit: u32) -> Result<Option<Copied>> {
        let stored = self.0.get(COPIED, &key.to_string()).await?;
        let copied = stored.and_then(|copied| serde_json::from_value::<Copied>(copied).ok());
        Ok(copied.filter(|copied| copied.limit == limit))
    }

    /// Somebody decided on the limit; it is theirs from now on.
    pub async fn forget(&self, key: &LimitKey) -> Result<()> {
        self.0.delete(COPIED, &key.to_string()).await.map(drop)
    }
}

/// Copies the limits. Has to be done before any agent is launched.
pub struct SeparateLimits {
    pub agents: Arc<dyn Repository<AgentDefinition>>,
    pub runners: Arc<dyn Repository<Runner>>,
    pub values: Arc<dyn KeyValueStore>,
}

impl SeparateLimits {
    /// Safe to repeat and to do in several processes at once: a limit only
    /// gets lower, and to the same value. Whoever comes after it is done
    /// changes nothing, whatever people have set since.
    pub async fn run(&self) -> Result<()> {
        if self.values.get(DONE, NAME).await?.is_some() {
            return Ok(());
        }
        let agents = self.agents.list().await?;
        for runner in self.runners.list().await? {
            // The repository would take it back; the old rule stays for these.
            if !is_bounded_by_agents(&runner) {
                self.copy(&runner.id, &agents).await?;
            }
        }
        self.values.set(DONE, NAME, json!({ "at": Utc::now() }), None).await
    }

    async fn copy(&self, runner_id: &str, agents: &[AgentDefinition]) -> Result<()> {
        let mut lowered = BTreeMap::new();
        let lower = |runner: &mut Runner| {
            let limits = lowest_limits(runner, agents);
            lowered = limits.into_iter().filter(|(name, l)| runner.agent_concurrency.get(name) != Some(l)).collect();
            runner.agent_concurrency.extend(lowered.clone());
            !lowered.is_empty()
        };
        let Some(runner) = edit(&*self.runners, runner_id, lower).await? else { return Ok(()) };
        for (acp_agent, limit) in lowered {
            let users =
                users_of(&runner, agents).filter(|(name, agent)| *name == acp_agent && limit_of(agent) == Some(limit));
            let agent_ids: Vec<String> = users.map(|(_, agent)| agent.id.clone()).collect();
            tracing::info!(
                runner = runner_id,
                acp_agent,
                limit,
                ?agent_ids,
                "copied a concurrency limit to the machine"
            );
            let key = LimitKey::Runner { runner_id: runner_id.to_owned(), acp_agent };
            self.values.set(COPIED, &key.to_string(), json!(Copied { limit, agent_ids, at: Utc::now() }), None).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "upgrade_tests.rs"]
mod tests;

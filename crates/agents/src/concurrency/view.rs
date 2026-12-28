//! The live view behind `GET /agent-runtimes/concurrency`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use carrier_core::model::{AgentDefinition, Caller, Owned, WorkflowDefinition};
use carrier_core::ports::{AccessPolicy, LeaseInfo, Repository};
use carrier_core::{json, Result, Value};

use super::{Entry, RuntimeKey, Slots};
use crate::ports::Visibility;

/// What decides on the part of the view a caller gets.
pub struct Viewer<'a> {
    pub caller: &'a Caller,
    pub visibility: &'a dyn Visibility,
    pub workflows: &'a dyn Repository<WorkflowDefinition>,
    pub policy: &'a dyn AccessPolicy,
}

impl Viewer<'_> {
    fn sees<T: Owned>(&self, item: Option<T>) -> bool {
        item.is_some_and(|i| self.visibility.can_see(self.caller, i.standing()))
    }
}

impl Slots {
    /// Holders and queue per runtime the viewer can see. Runs of workflows
    /// they cannot see are counted but not named.
    pub async fn view(&self, key: Option<&str>, viewer: &Viewer<'_>) -> Result<Vec<Value>> {
        let limits: BTreeMap<String, u32> = self.limits().await?.into_iter().map(|(k, l)| (k.to_string(), l)).collect();
        let mut live = self.leases.keys("agent:").await?;
        live.extend(self.leases.keys("runner:").await?);
        let keys: BTreeSet<String> =
            live.into_iter().chain(limits.keys().cloned()).filter(|k| key.is_none_or(|key| key == k)).collect();
        let mut seen = HashMap::new();
        let mut rows = Vec::new();
        for key in keys {
            let Some(runtime) = RuntimeKey::parse(&key) else { continue };
            if !self.visible(&runtime, viewer).await? {
                continue;
            }
            let (holders, queue) = self.leases.inspect_detailed(&key).await?;
            let limit = limits.get(&key);
            if limit.is_none() && holders.is_empty() && queue.is_empty() {
                continue;
            }
            let mut held = Vec::new();
            for holder in &holders {
                let mut row = self.row(holder, viewer, &mut seen).await?;
                row["acquired_at"] = json!(holder.since);
                held.push(row);
            }
            let mut queued = Vec::new();
            for (ahead, waiter) in queue.iter().enumerate() {
                let mut row = self.row(waiter, viewer, &mut seen).await?;
                row["position"] = json!(ahead + 1);
                row["enqueued_at"] = json!(waiter.since);
                queued.push(row);
            }
            let (kind, runner_id, acp_agent, agent_id) = match &runtime {
                RuntimeKey::Agent(id) => ("agent", None, None, Some(id)),
                RuntimeKey::Runner { runner_id, acp_agent } => {
                    ("runner", Some(runner_id), Some(acp_agent).filter(|a| !a.is_empty()), None)
                }
            };
            rows.push(json!({
                "key": key, "kind": kind, "runner_id": runner_id, "acp_agent": acp_agent, "agent_id": agent_id,
                "limit": limit, "holders": held, "queue": queued,
            }));
        }
        Ok(rows)
    }

    async fn visible(&self, runtime: &RuntimeKey, viewer: &Viewer<'_>) -> Result<bool> {
        Ok(match runtime {
            RuntimeKey::Agent(id) => viewer.sees::<AgentDefinition>(self.agents.get(id).await?),
            RuntimeKey::Runner { runner_id, .. } => viewer.sees(self.runners.get(runner_id).await?),
        })
    }

    async fn row(&self, info: &LeaseInfo, viewer: &Viewer<'_>, seen: &mut HashMap<String, bool>) -> Result<Value> {
        let entry: Option<Entry> = serde_json::from_value(Value::Object(info.details.clone())).ok();
        let shown = match &entry {
            None => false,
            Some(entry) => match seen.get(&entry.workflow_id) {
                Some(visible) => *visible,
                None => {
                    let workflow = viewer.workflows.get(&entry.workflow_id).await?;
                    let visible = match &workflow {
                        Some(workflow) => viewer.policy.can_see(viewer.caller, workflow),
                        None => matches!(viewer.caller, Caller::System),
                    };
                    seen.insert(entry.workflow_id.clone(), visible);
                    visible
                }
            },
        };
        let named = entry.as_ref().filter(|_| shown);
        Ok(json!({
            "id": named.map(|_| &info.lease.holder),
            "run_id": named.map(|e| &e.run_id),
            "step_id": named.map(|e| &e.step_id),
            "agent_id": named.map(|e| &e.agent_id),
            "workflow_id": named.map(|e| &e.workflow_id),
            "hidden": !shown,
            // Renewed every quarter of its life.
            "heartbeat_at": info.lease.expires_at - chrono::Duration::from_std(self.ttl).unwrap_or_default(),
            "expires_at": info.lease.expires_at,
        }))
    }
}

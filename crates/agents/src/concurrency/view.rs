//! What the live views show: who holds slots, who waits, as far as the viewer
//! may know. [`Slots::view`] is behind `GET /agent-runtimes/concurrency`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use carrier_core::model::{AgentDefinition, Caller, Owned, WorkflowDefinition};
use carrier_core::ports::{AccessPolicy, LeaseInfo, Repository};
use carrier_core::{json, Object, Result, Value};
use serde::Deserialize;

use super::{LimitKey, Slots};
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

/// The details of a lease: a step ([`super::Entry`]) or a run.
#[derive(Deserialize)]
struct Details {
    run_id: String,
    workflow_id: String,
    #[serde(default)]
    step_id: Option<String>,
    #[serde(default)]
    agent_id: Option<String>,
}

/// Names of workflows by id; `None` for one the viewer may not see.
pub(super) type Names = HashMap<String, Option<String>>;

/// Who has the slots of one key, and who waits for them.
pub(super) struct Occupancy {
    pub holders: Vec<Value>,
    pub queue: Vec<Value>,
}

impl Slots {
    /// Holders and queue per agent and runtime the viewer can see. Runs of
    /// workflows they cannot see are counted but not named.
    pub async fn view(&self, key: Option<&str>, viewer: &Viewer<'_>) -> Result<Vec<Value>> {
        let limits: BTreeMap<String, u32> = self.limits().await?.into_iter().map(|(k, l)| (k.to_string(), l)).collect();
        let mut live = self.leases.keys("agent:").await?;
        live.extend(self.leases.keys("runner:").await?);
        let keys: BTreeSet<String> =
            live.into_iter().chain(limits.keys().cloned()).filter(|k| key.is_none_or(|key| key == k)).collect();
        let mut names = Names::new();
        let mut rows = Vec::new();
        for key in keys {
            let Some(parsed) = LimitKey::parse(&key) else { continue };
            if !self.visible(&parsed, viewer).await? {
                continue;
            }
            let Occupancy { mut holders, mut queue } = self.occupancy(&key, viewer, &mut names).await?;
            let limit = limits.get(&key);
            if limit.is_none() && holders.is_empty() && queue.is_empty() {
                continue;
            }
            for row in holders.iter_mut().chain(&mut queue).filter_map(Value::as_object_mut) {
                row.shift_remove("workflow_name");
            }
            let (kind, runner_id, acp_agent, agent_id) = match &parsed {
                LimitKey::Workflow(_) => continue,
                LimitKey::Agent(id) => ("agent", None, None, Some(id)),
                LimitKey::Runner { runner_id, acp_agent } => {
                    ("runner", Some(runner_id), Some(acp_agent).filter(|a| !a.is_empty()), None)
                }
            };
            rows.push(json!({
                "key": key, "kind": kind, "runner_id": runner_id, "acp_agent": acp_agent, "agent_id": agent_id,
                "limit": limit, "holders": holders, "queue": queue,
            }));
        }
        Ok(rows)
    }

    async fn visible(&self, key: &LimitKey, viewer: &Viewer<'_>) -> Result<bool> {
        Ok(match key {
            LimitKey::Workflow(_) => false,
            LimitKey::Agent(id) => viewer.sees::<AgentDefinition>(self.agents.get(id).await?),
            LimitKey::Runner { runner_id, .. } => viewer.sees(self.runners.get(runner_id).await?),
        })
    }

    pub(super) async fn occupancy(&self, key: &str, viewer: &Viewer<'_>, names: &mut Names) -> Result<Occupancy> {
        let (held, waiting) = self.leases.inspect_detailed(key).await?;
        let (mut holders, mut queue) = (Vec::new(), Vec::new());
        for holder in &held {
            let mut row = self.row(holder, viewer, names).await?;
            row.insert("acquired_at".into(), json!(holder.since));
            holders.push(row.into());
        }
        for (ahead, waiter) in waiting.iter().enumerate() {
            let mut row = self.row(waiter, viewer, names).await?;
            row.insert("position".into(), json!(ahead + 1));
            row.insert("enqueued_at".into(), json!(waiter.since));
            queue.push(row.into());
        }
        Ok(Occupancy { holders, queue })
    }

    async fn row(&self, info: &LeaseInfo, viewer: &Viewer<'_>, names: &mut Names) -> Result<Object> {
        let details: Option<Details> = serde_json::from_value(Value::Object(info.details.clone())).ok();
        let mut name = None;
        if let Some(Details { workflow_id: id, .. }) = &details {
            if !names.contains_key(id) {
                let shown = match viewer.workflows.get(id).await? {
                    Some(workflow) => viewer.policy.can_see(viewer.caller, &workflow).then(|| title(&workflow)),
                    None => matches!(viewer.caller, Caller::System).then(|| id.clone()),
                };
                names.insert(id.clone(), shown);
            }
            name = names.get(id).cloned().flatten();
        }
        let named = details.as_ref().filter(|_| name.is_some());
        let lived = chrono::Duration::from_std(self.timing.ttl).unwrap_or_default();
        let row = json!({
            "id": named.map(|_| &info.lease.holder),
            "run_id": named.map(|d| &d.run_id),
            "step_id": named.and_then(|d| d.step_id.as_ref()),
            "agent_id": named.and_then(|d| d.agent_id.as_ref()),
            "workflow_id": named.map(|d| &d.workflow_id),
            "workflow_name": name,
            "hidden": named.is_none(),
            // Renewed every quarter of its life.
            "heartbeat_at": info.lease.expires_at - lived,
            "expires_at": info.lease.expires_at,
        });
        let Value::Object(row) = row else { return Ok(Object::new()) };
        Ok(row)
    }
}

pub(super) fn title(workflow: &WorkflowDefinition) -> String {
    let WorkflowDefinition { id, name, .. } = workflow;
    if name.is_empty() { id } else { name }.clone()
}

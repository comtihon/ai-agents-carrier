use std::collections::{BTreeMap, BTreeSet};

use carrier_core::model::{Caller, ResourceKind};
use carrier_core::ports::{UsageCount, UsageKind};
use carrier_core::{json, Object, Result};
use chrono::{DateTime, TimeDelta, Utc};

use super::Statistics;
use crate::bucket::{full_hour, UsageBucket};
use crate::period::Window;
use crate::scene::{display_name, ranked, sum_by, total, Question, Scene};

/// An event and what it triggers. Everybody who may read sees every event.
#[derive(Debug, Clone)]
pub struct EventFacts {
    pub id: String,
    pub name: String,
    pub topic: String,
    /// Workflows with a trigger for it, whoever may see them.
    pub workflows: Vec<String>,
}

/// Of the last sixty minutes: the hour that has begun and, for the minutes it
/// lacks, a share of the one before.
fn last_hour(buckets: &[&UsageBucket], now: DateTime<Utc>) -> i64 {
    let hour = full_hour(now);
    let sum = |at| buckets.iter().filter(|b| b.at == at).map(|b| b.count.count).sum::<i64>();
    let missing = 1.0 - (now - hour).num_seconds() as f64 / 3600.0;
    sum(hour) + (sum(hour - TimeDelta::hours(1)) as f64 * missing).round() as i64
}

fn received(bucket: &UsageBucket) -> bool {
    bucket.key.outcome.as_deref() == Some("received")
}

impl Statistics {
    pub async fn events(&self, caller: &Caller, asked: Question, top: usize, facts: &[EventFacts]) -> Result<Object> {
        let scene = Scene::new(&self.ledger, &self.catalog, caller, asked).await?;
        let facts: BTreeMap<_, _> = facts.iter().map(|event| (event.id.as_str(), event)).collect();
        let may_know =
            |id: Option<&String>| id.is_some_and(|id| scene.is_super_admin || facts.contains_key(id.as_str()));
        let now = scene.window.to;
        let recent = Window { from: full_hour(now) - TimeDelta::hours(1), to: now, hourly: true };
        let mut used = scene.read(&[UsageKind::Event]).await?;
        let mut lately = scene.read_in(&[UsageKind::Event], &recent).await?;
        used.retain(|bucket| may_know(bucket.key.event_id.as_ref()));
        lately.retain(|bucket| received(bucket) && may_know(bucket.key.event_id.as_ref()));

        // Of the time that was watched.
        let since = scene.recorded_since.map_or(now, |since| since.max(scene.window.from));
        let hours = ((now - since).num_seconds() as f64 / 3600.0).max(1.0);
        let per_hour = |n: i64| (n as f64 / hours * 100.0).round() / 100.0;

        let arrived = sum_by(used.iter().filter(|b| received(b)), |key| key.event_id.clone());
        let started = sum_by(&used, |key| key.event_id.clone().filter(|_| key.outcome.as_deref() == Some("started")));
        let ids: BTreeSet<_> = facts.keys().map(|id| (*id).to_owned()).chain(arrived.keys().cloned()).collect();
        let connected = |id: &str| -> Vec<&String> {
            let named = facts.get(id).into_iter().flat_map(|event| &event.workflows);
            named.filter(|w| scene.workflows.exists(w) && scene.workflows.name(w).is_some()).collect()
        };
        let rows = ids.into_iter().map(|id| {
            let of = |sums: &BTreeMap<String, UsageCount>| sums.get(&id).map_or(0, |sum| sum.count);
            let mine: Vec<_> = lately.iter().filter(|b| b.key.event_id.as_ref() == Some(&id)).collect();
            let event = facts.get(id.as_str());
            let row = json!({
                "id": id, "name": event.map_or(&id, |e| if e.name.is_empty() { &e.id } else { &e.name }),
                "topic": event.map(|e| &e.topic), "received": of(&arrived), "started": of(&started),
                "per_hour": per_hour(of(&arrived)), "last_hour": last_hour(&mine, now), "workflows": connected(&id),
            });
            (of(&arrived), id, row)
        });
        let rows = ranked(rows.collect(), top);

        // The rest of the picture: what those events lead to.
        let shown: BTreeSet<&str> =
            rows.iter().flat_map(|row| row["workflows"].as_array()).flatten().filter_map(|id| id.as_str()).collect();
        let agents = scene.known(ResourceKind::Agent).await?;
        let mut used_agents = BTreeMap::new();
        let mut workflows = Vec::new();
        for workflow in scene.workflows.visible().filter(|w| shown.contains(w.id.as_str())) {
            let mut theirs = BTreeSet::new();
            for reference in workflow.references.iter().filter(|r| r.kind == ResourceKind::Agent) {
                if let Some(named) = agents.name(&reference.id).filter(|named| !named.deleted) {
                    used_agents.insert(reference.id.clone(), named.name);
                    theirs.insert(&reference.id);
                }
            }
            workflows.push(json!({ "id": workflow.id, "name": display_name(workflow), "agents": theirs }));
        }
        let agents: Vec<_> = used_agents.iter().map(|(id, name)| json!({ "id": id, "name": name })).collect();
        let all = total(used.iter().filter(|b| received(b))).count;
        Ok(scene.answer(json!({
            "totals": {
                "received": all, "per_hour": per_hour(all), "last_hour": last_hour(&lately.iter().collect::<Vec<_>>(), now),
            },
            "events": rows, "workflows": workflows, "agents": agents,
        })))
    }
}

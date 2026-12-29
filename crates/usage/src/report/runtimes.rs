use std::collections::{BTreeMap, BTreeSet};

use carrier_core::model::{Caller, ResourceKind};
use carrier_core::ports::{UsageCount, UsageKey, UsageKind};
use carrier_core::{json, Error, Object, Result, Value};

use super::Statistics;
use crate::bucket::UsageBucket;
use crate::scene::{ranked, sum_by, tokens_of, total, Known, Named, Question, Scene};
use crate::Tokens;

/// Runtimes that are part of the deployment, not somebody's.
const BUILT_IN: [&str; 3] = ["local", "docker", "k8s"];

/// The one row a use belongs to: what went through a pool is the pool's.
fn row_of(key: &UsageKey) -> Option<String> {
    match key.runtime.as_deref()? {
        "pool" => Some(format!("pool:{}", key.pool_id.as_ref()?)),
        "runner" => Some(format!("runner:{}", key.runner_id.as_ref()?)),
        kind => Some(kind.to_owned()),
    }
}

struct Places {
    runners: Known,
    pools: Known,
    agents: Known,
}

impl Places {
    async fn of(scene: &Scene<'_>) -> Result<Self> {
        Ok(Self {
            runners: scene.known(ResourceKind::Runner).await?,
            pools: scene.known(ResourceKind::Pool).await?,
            agents: scene.known(ResourceKind::Agent).await?,
        })
    }

    /// Kind, id and name of a row; `None` when the caller may not know of it.
    fn find<'k>(&self, key: &'k str) -> Option<(&'k str, Option<&'k str>, Named)> {
        match key.split_once(':') {
            Some(("runner", id)) => Some(("runner", Some(id), self.runners.name(id)?)),
            Some(("pool", id)) => Some(("pool", Some(id), self.pools.name(id)?)),
            None if BUILT_IN.contains(&key) => Some((key, None, Named { name: Some(key.to_owned()), deleted: false })),
            _ => None,
        }
    }

    /// How the work of a pool is divided. Members the caller may not know of
    /// are one row without a name.
    fn members(&self, used: &[&UsageBucket]) -> Vec<Value> {
        let known = |known: &Known, id: &Option<String>| id.clone().filter(|id| known.name(id).is_some());
        let sums = sum_by(used.iter().copied(), |key| {
            Some((known(&self.agents, &key.member_id), known(&self.runners, &key.runner_id)))
        });
        let name = |known: &Known, id: &Option<String>| known.name(id.as_deref()?)?.name;
        let rows = sums.into_iter().map(|((agent, runner), sum)| {
            let row = json!({
                "agent_id": agent, "agent_name": name(&self.agents, &agent),
                "runner_id": runner, "runner_name": name(&self.runners, &runner),
                "runs": sum.runs, "steps": sum.count, "tokens": Tokens::from(sum),
            });
            (tokens_of(&sum), format!("{agent:?}{runner:?}"), row)
        });
        ranked(rows.collect(), usize::MAX)
    }
}

fn distinct<'b>(used: &[&'b UsageBucket], id: impl Fn(&'b UsageKey) -> Option<&'b String>, known: &Known) -> usize {
    used.iter().filter_map(|b| id(&b.key)).filter(|id| known.name(id).is_some()).collect::<BTreeSet<_>>().len()
}

fn share(sum: &UsageCount) -> Value {
    json!({ "runs": sum.runs, "steps": sum.count, "tokens": Tokens::from(*sum) })
}

impl Statistics {
    pub async fn runtimes(&self, caller: &Caller, asked: Question) -> Result<Object> {
        let scene = Scene::new(&self.ledger, &self.catalog, caller, asked).await?;
        let places = Places::of(&scene).await?;
        let used = scene.read(&[UsageKind::Agent]).await?;
        let mut rows: BTreeMap<String, Vec<&UsageBucket>> = BTreeMap::new();
        let machines = places.runners.visible().map(|r| format!("runner:{}", r.id));
        for key in machines.chain(places.pools.visible().map(|p| format!("pool:{}", p.id))) {
            rows.insert(key, Vec::new());
        }
        for bucket in &used {
            if let Some(key) = row_of(&bucket.key) {
                rows.entry(key).or_default().push(bucket);
            }
        }
        let rows = rows.into_iter().filter_map(|(key, own)| {
            let (kind, id, named) = places.find(&key)?;
            let sum = total(own.iter().copied());
            // For information; these uses are in the rows of the pools.
            let pooled =
                |b: &&UsageBucket| b.key.runtime.as_deref() == Some("pool") && b.key.runner_id.as_deref() == id;
            let row = json!({
                "key": key, "kind": kind, "id": id, "name": named.name, "deleted": named.deleted,
                "workflows": distinct(&own, |key| key.workflow_id.as_ref(), &scene.workflows),
                "agents": distinct(&own, |key| key.agent_id.as_ref(), &places.agents),
                "runs": sum.runs, "steps": sum.count, "tokens": Tokens::from(sum),
                "members": if kind == "pool" { places.members(&own) } else { Vec::new() },
                "via_pools": (kind == "runner").then(|| share(&total(used.iter().filter(pooled)))),
            });
            Some((tokens_of(&sum), key.clone(), row))
        });
        Ok(scene.answer(json!({ "runtimes": ranked(rows.collect(), usize::MAX) })))
    }

    /// What used one runtime; `key` as [`Self::runtimes`] gives it.
    pub async fn runtime_usage(&self, caller: &Caller, asked: Question, key: &str) -> Result<Object> {
        let scene = Scene::new(&self.ledger, &self.catalog, caller, asked).await?;
        let places = Places::of(&scene).await?;
        let missing = || Error::not_found("Runtime", key);
        let (_, id, named) = places.find(key).ok_or_else(missing)?;
        let mut used = scene.read(&[UsageKind::Agent]).await?;
        used.retain(|bucket| row_of(&bucket.key).as_deref() == Some(key));
        // One that is gone is known by its use alone.
        if id.is_some() && named.deleted && used.is_empty() {
            return Err(missing());
        }
        let rows =
            |known: &Known, id: fn(&UsageKey) -> Option<String>, count: fn(&UsageCount) -> (&'static str, i64)| {
                let rows = sum_by(&used, id).into_iter().filter_map(|(id, sum)| {
                    let (name, n) = count(&sum);
                    let row = json!({ "id": id, "name": known.name(&id)?.name, name: n, "tokens": Tokens::from(sum) });
                    Some((tokens_of(&sum), id, row))
                });
                ranked(rows.collect(), usize::MAX)
            };
        Ok(scene.answer(json!({
            "workflows": rows(&scene.workflows, |key| key.workflow_id.clone(), |sum| ("runs", sum.runs)),
            "agents": rows(&places.agents, |key| key.agent_id.clone(), |sum| ("steps", sum.count)),
        })))
    }
}

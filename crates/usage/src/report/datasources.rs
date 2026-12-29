use std::collections::BTreeMap;

use carrier_core::model::{Caller, ResourceKind};
use carrier_core::ports::{UsageCount, UsageKind};
use carrier_core::{json, Object, Result};

use super::Statistics;
use crate::scene::{ranked, sum_by, total, Question, Scene};

/// What a data source is, besides its access.
#[derive(Debug, Clone)]
pub struct SourceFacts {
    pub id: String,
    pub kind: String,
    /// `read`, `write`, `delete` or `unknown`.
    pub risk: &'static str,
    /// The system it belongs to.
    pub cluster: String,
    /// Set by a person instead of found out.
    pub cluster_override: Option<String>,
}

fn traffic(sum: &UsageCount) -> i64 {
    sum.bytes_in + sum.bytes_out
}

impl Statistics {
    /// `facts`: of every data source; those the caller may not see are left
    /// out here.
    pub async fn datasources(&self, caller: &Caller, asked: Question, facts: &[SourceFacts]) -> Result<Object> {
        let scene = Scene::new(&self.ledger, &self.catalog, caller, asked).await?;
        let sources = scene.known(ResourceKind::DataSource).await?;
        let mut used = scene.read(&[UsageKind::Datasource]).await?;
        // Without a workflow only the source says who may know of it.
        used.retain(|bucket| {
            let seen = bucket.key.source_id.as_ref().is_some_and(|id| sources.name(id).is_some());
            bucket.key.workflow_id.is_some() || seen
        });
        let sums = sum_by(&used, |key| key.source_id.clone());
        let failed = sum_by(&used, |key| key.source_id.clone().filter(|_| key.outcome.as_deref() == Some("failed")));
        let facts: BTreeMap<_, _> = facts.iter().map(|facts| (&facts.id, facts)).collect();
        let mut ids: Vec<_> = sources.visible().map(|source| source.id.clone()).collect();
        ids.extend(sums.keys().filter(|id| !sources.exists(id)).cloned());
        let mut clusters: BTreeMap<String, (Vec<String>, UsageCount)> = BTreeMap::new();
        let mut rows = Vec::new();
        for id in ids {
            let Some(named) = sources.name(&id) else { continue };
            let sum = sums.get(&id).copied().unwrap_or_default();
            let known = facts.get(&id);
            if let Some(known) = known {
                let cluster = clusters.entry(known.cluster.clone()).or_default();
                cluster.0.push(id.clone());
                cluster.1 += sum;
            }
            let uses = |w: &&carrier_auth::access::Resource| {
                w.references.iter().any(|r| r.kind == ResourceKind::DataSource && r.id == id)
            };
            let row = json!({
                "id": id, "name": named.name, "deleted": named.deleted,
                "kind": known.map(|k| &k.kind), "risk": known.map_or("unknown", |k| k.risk),
                "cluster": known.map(|k| &k.cluster), "cluster_override": known.and_then(|k| k.cluster_override.as_ref()),
                "bytes_in": sum.bytes_in, "bytes_out": sum.bytes_out, "calls": sum.count,
                "failed": failed.get(&id).map_or(0, |sum| sum.count),
                "workflows": scene.workflows.visible().filter(uses).count(),
            });
            rows.push((traffic(&sum), id, row));
        }
        let clusters = clusters.into_iter().map(|(name, (ids, sum))| {
            let row = json!({
                "name": name, "datasource_ids": ids, "bytes_in": sum.bytes_in, "bytes_out": sum.bytes_out,
            });
            (traffic(&sum), name, row)
        });
        let all = total(&used);
        Ok(scene.answer(json!({
            "totals": { "bytes_in": all.bytes_in, "bytes_out": all.bytes_out, "calls": all.count },
            "clusters": ranked(clusters.collect(), usize::MAX),
            "datasources": ranked(rows, usize::MAX),
        })))
    }
}

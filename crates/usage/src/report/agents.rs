use std::collections::BTreeSet;

use carrier_core::model::{Caller, ResourceKind};
use carrier_core::ports::UsageKind;
use carrier_core::{json, Object, Result};

use super::Statistics;
use crate::scene::{ranked, sum_by, tokens_of, total, Question, Scene};
use crate::Tokens;

/// An agent at work right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveAgent {
    pub workflow_id: String,
    pub agent_id: String,
}

impl Statistics {
    pub async fn agents(&self, caller: &Caller, asked: Question, active: &[ActiveAgent]) -> Result<Object> {
        let scene = Scene::new(&self.ledger, &self.catalog, caller, asked).await?;
        let agents = scene.known(ResourceKind::Agent).await?;
        let used = scene.read(&[UsageKind::Agent]).await?;
        let sums = sum_by(&used, |key| key.agent_id.clone());
        let failed = sum_by(&used, |key| key.agent_id.clone().filter(|_| key.outcome.as_deref() == Some("failed")));
        let active: Vec<_> = active.iter().filter(|a| scene.workflows.name(&a.workflow_id).is_some()).collect();
        let builtin: BTreeSet<_> = agents.visible().filter(|a| a.builtin).map(|a| a.id.clone()).collect();
        let ids: BTreeSet<_> = agents.visible().map(|a| a.id.clone()).chain(sums.keys().cloned()).collect();
        let rows = ids.into_iter().filter_map(|id| {
            let named = agents.name(&id)?;
            let sum = sums.get(&id).copied().unwrap_or_default();
            let uses = |r: &&carrier_core::model::Reference| r.kind == ResourceKind::Agent && r.id == id;
            let workflows = scene.workflows.visible().filter(|w| w.references.iter().any(|r| uses(&r))).count();
            let row = json!({
                "id": id, "name": named.name, "builtin": builtin.contains(&id), "deleted": named.deleted,
                "tokens": Tokens::from(sum), "steps": sum.count,
                "failed": failed.get(&id).map_or(0, |sum| sum.count),
                "workflows": workflows,
                "active_now": active.iter().filter(|a| a.agent_id == id).count(),
            });
            Some((tokens_of(&sum), id, row))
        });
        Ok(scene.answer(json!({
            "active_now": active.len(),
            "tokens": Tokens::from(total(&used)),
            "agents": ranked(rows.collect(), usize::MAX),
        })))
    }
}

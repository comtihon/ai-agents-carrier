use std::collections::BTreeMap;

use carrier_core::model::{Caller, ResourceKind};
use carrier_core::ports::{UsageCount, UsageKind};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};

use super::Statistics;
use crate::bucket::UsedKind;
use crate::scene::{display_name, sum_by, Question, Scene};

/// What a script is, besides its access.
#[derive(Debug, Clone)]
pub struct ScriptFacts {
    pub id: String,
    pub created_at: Option<DateTime<Utc>>,
}

struct Use<'a> {
    scene: &'a Scene<'a>,
    last: BTreeMap<String, DateTime<Utc>>,
    sums: BTreeMap<String, UsageCount>,
    created: BTreeMap<&'a str, Option<DateTime<Utc>>>,
}

impl Use<'_> {
    fn row(&self, script: &carrier_auth::access::Resource) -> Value {
        let id = &script.id;
        let uses = |w: &&carrier_auth::access::Resource| {
            w.references.iter().any(|r| r.kind == ResourceKind::Script && r.id == *id)
        };
        let visible: Vec<_> = self.scene.workflows.visible().filter(uses).collect();
        let hidden = self.scene.workflows.hidden().filter(uses).count();
        let named: Vec<_> = visible.iter().map(|w| json!({ "id": w.id, "name": display_name(w) })).collect();
        json!({
            "id": id, "name": display_name(script), "workflow_count": named.len() + hidden, "workflows": named,
            "hidden_workflows": hidden,
            "creator": { "id": script.ownership.owner_id, "name": script.ownership.owner_name },
            "created_at": self.created.get(id.as_str()), "last_used_at": self.last.get(id),
            "uses": self.sums.get(id).map_or(0, |sum| sum.count),
        })
    }
}

impl Statistics {
    async fn script_rows(&self, scene: &Scene<'_>, facts: &[ScriptFacts], only: Option<&str>) -> Result<Vec<Value>> {
        let used = scene.read(&[UsageKind::Script]).await?;
        let view = Use {
            scene,
            last: match only {
                Some(id) => {
                    let last = self.ledger.last_used_one(UsedKind::Script, id).await?;
                    last.map(|at| (id.to_owned(), at)).into_iter().collect()
                }
                None => self.ledger.last_used(UsedKind::Script).await?,
            },
            sums: sum_by(&used, |key| key.script_id.clone()),
            created: facts.iter().map(|facts| (facts.id.as_str(), facts.created_at)).collect(),
        };
        let scripts = scene.known(ResourceKind::Script).await?;
        Ok(scripts.visible().filter(|s| only.is_none_or(|id| s.id == id)).map(|script| view.row(script)).collect())
    }

    /// `facts`: of every script; those the caller may not see are left out
    /// here.
    pub async fn scripts(&self, caller: &Caller, asked: Question, facts: &[ScriptFacts]) -> Result<Object> {
        let scene = Scene::new(&self.ledger, &self.catalog, caller, asked).await?;
        let scripts = self.script_rows(&scene, facts, None).await?;
        Ok(scene.answer(json!({ "scripts": scripts })))
    }

    pub async fn script(&self, caller: &Caller, asked: Question, facts: &[ScriptFacts], id: &str) -> Result<Object> {
        let scene = Scene::new(&self.ledger, &self.catalog, caller, asked).await?;
        let script = self.script_rows(&scene, facts, Some(id)).await?.pop();
        Ok(scene.answer(script.ok_or_else(|| Error::not_found("Script", id))?))
    }
}

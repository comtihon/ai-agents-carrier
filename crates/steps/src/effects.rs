use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use carrier_core::ports::{KeyValueStore, Suspension};
use carrier_core::{Result, Value};
use carrier_graph::NodeContext;

const NAMESPACE: &str = "step_effects";
/// Longer than any replay: a crashed run is taken over within minutes.
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

/// Remembers effects on the outside world, so that a step that runs again
/// after a crash does not repeat them. A process that dies between the effect
/// and the record repeats it once: losing an approval request would be worse
/// than showing it twice.
#[derive(Clone)]
pub struct Effects {
    store: Arc<dyn KeyValueStore>,
}

/// Names one effect of one visit of one step.
#[derive(Debug, Clone)]
pub struct EffectKey {
    name: String,
    /// Whether this visit may have had the effect already. A retried run
    /// counts its visits anew, so a record found on a first execution belongs
    /// to an older visit.
    replay: bool,
}

impl EffectKey {
    pub fn of(ctx: &NodeContext, label: &str) -> Self {
        Self::at(Suspension::of(ctx), label)
    }

    pub fn at(at: Suspension<'_>, label: &str) -> Self {
        let Suspension { run_id, step_id, visit, replayed, .. } = at;
        Self { name: format!("{run_id}:{step_id}:{visit}:{label}"), replay: replayed }
    }
}

impl Effects {
    pub fn new(store: Arc<dyn KeyValueStore>) -> Self {
        Self { store }
    }

    /// The result this visit recorded; a leftover of an older visit is removed.
    pub async fn recall(&self, key: &EffectKey) -> Result<Option<Value>> {
        if key.replay {
            return self.store.get(NAMESPACE, &key.name).await;
        }
        self.forget(key).await?;
        Ok(None)
    }

    pub async fn record(&self, key: &EffectKey, result: Value) -> Result<()> {
        self.store.set(NAMESPACE, &key.name, result, Some(KEEP)).await
    }

    pub async fn forget(&self, key: &EffectKey) -> Result<()> {
        self.store.delete(NAMESPACE, &key.name).await.map(drop)
    }

    /// The recorded result, or run `effect` and record what it returns. A
    /// store that is down does not stop the effect.
    pub async fn once<F>(&self, key: &EffectKey, effect: F) -> Result<Value>
    where
        F: Future<Output = Result<Value>>,
    {
        match self.recall(key).await {
            Ok(Some(earlier)) => return Ok(earlier),
            Ok(None) => {}
            Err(error) => tracing::warn!(effect = key.name, %error, "cannot read a recorded effect"),
        }
        let result = effect.await?;
        if let Err(error) = self.record(key, result.clone()).await {
            tracing::warn!(effect = key.name, %error, "cannot record an effect");
        }
        Ok(result)
    }
}

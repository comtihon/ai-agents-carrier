use carrier_core::model::Caller;
use carrier_core::ports::{UsageCount, UsageKind};
use carrier_core::{json, Object, Result, Value};

use super::Statistics;
use crate::bucket::UsageBucket;
use crate::scene::{ranked, sum_by, tokens_of, total, Question, Scene};
use crate::Tokens;

/// The kinds of usage that cost a workflow tokens.
pub(super) const WORK: [UsageKind; 2] = [UsageKind::Agent, UsageKind::Llm];

/// Runs by how they ended.
pub(super) fn run_totals<'b>(runs: impl IntoIterator<Item = &'b UsageBucket>) -> Value {
    let by = sum_by(runs, |key| key.outcome.clone());
    let of = |outcome: &str| by.get(outcome).map_or(0, |sum| sum.count);
    let mut all = UsageCount::default();
    by.values().for_each(|sum| all += *sum);
    let average = (all.count > 0).then(|| (all.duration_ms as f64 / all.count as f64).round() / 1000.0);
    json!({
        "runs": all.count, "succeeded": of("succeeded"), "failed": of("failed"), "cancelled": of("cancelled"),
        "rejected": of("rejected"), "average_seconds": average,
    })
}

impl Statistics {
    /// `active`: the workflow of every run that has not ended.
    pub async fn runs(&self, caller: &Caller, asked: Question, top: usize, active: &[String]) -> Result<Object> {
        let scene = Scene::new(&self.ledger, &self.catalog, caller, asked).await?;
        let (runs, mut work) = (scene.read(&[UsageKind::Run]).await?, scene.read(&WORK).await?);
        // Calls outside any run are the business of who made them.
        work.retain(|bucket| bucket.key.workflow_id.is_some());
        let window = &scene.window;
        let mut series = std::collections::BTreeMap::new();
        for at in window.steps() {
            series.insert(at, [0; 3]);
        }
        for bucket in &runs {
            let place = match bucket.key.outcome.as_deref() {
                Some("succeeded") => 0,
                Some("failed") => 1,
                _ => 2,
            };
            series.entry(window.step_of(bucket.at)).or_insert([0; 3])[place] += bucket.count.count;
        }
        let series: Vec<_> = series
            .into_iter()
            .map(|(at, [succeeded, failed, other])| {
                json!({ "at": at, "succeeded": succeeded, "failed": failed, "other": other })
            })
            .collect();
        let counts = sum_by(&runs, |key| key.workflow_id.clone());
        let by_workflow = sum_by(&work, |key| key.workflow_id.clone());
        let rows = by_workflow.into_iter().filter(|(_, sum)| tokens_of(sum) > 0).filter_map(|(id, sum)| {
            let named = scene.workflows.name(&id)?;
            let row = json!({
                "id": id, "name": named.name, "deleted": named.deleted, "tokens": Tokens::from(sum),
                "runs": counts.get(&id).map_or(0, |sum| sum.count),
            });
            Some((tokens_of(&sum), id, row))
        });
        Ok(scene.answer(json!({
            "runs_since": self.ledger.runs_since().await?,
            "totals": run_totals(&runs),
            "active_now": active.iter().filter(|id| scene.workflows.name(id).is_some()).count(),
            "bucket": if window.hourly { "hour" } else { "day" },
            "series": series,
            "tokens": Tokens::from(total(&work)),
            "tokens_by_workflow": ranked(rows.collect(), top),
        })))
    }
}

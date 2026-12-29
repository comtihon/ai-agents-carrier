use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{Run, RunKind, RunOutcome, RunStatus};
use carrier_core::ports::{
    team_of_run, RunFilter, RunListener, RunStore, UsageCount, UsageKey, UsageKind, UsageRecord,
};
use carrier_core::{json, Result};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::Ledger;

const COUNTED: &str = "usage:run";
/// How long a run is remembered as counted. One retried even later counts as a
/// new one.
const REMEMBERED: Duration = Duration::from_secs(90 * 24 * 3600);

/// How far back runs from before the ledger are counted, and how many.
const BACKFILL: TimeDelta = TimeDelta::days(30);
const BACKFILL_MAX: u32 = 20_000;
const PAGE: u32 = 500;

/// What the counters hold of a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Counted {
    at: DateTime<Utc>,
    outcome: String,
    duration_ms: i64,
    input_tokens: i64,
    output_tokens: i64,
}

/// Counts runs when they end. A retried run stays one run.
pub struct RunUsage {
    ledger: Arc<Ledger>,
}

fn outcome(run: &Run) -> Option<&'static str> {
    Some(match run.outcome()? {
        RunOutcome::Succeeded => "succeeded",
        RunOutcome::CompletedWithErrors | RunOutcome::Failed => "failed",
        RunOutcome::Cancelled => "cancelled",
        RunOutcome::Rejected => "rejected",
    })
}

impl RunUsage {
    pub fn new(ledger: Arc<Ledger>) -> Self {
        Self { ledger }
    }

    fn key(run: &Run, kind: UsageKind) -> UsageKey {
        UsageKey {
            kind,
            workflow_id: Some(run.graph_id.clone()),
            user_id: run.started_by.clone(),
            team_id: team_of_run(run),
            ..UsageKey::default()
        }
    }

    async fn add_run(&self, run: &Run, counted: &Counted, sign: i64, live: bool) -> Result<()> {
        let key = UsageKey { outcome: Some(counted.outcome.clone()), ..Self::key(run, UsageKind::Run) };
        let count = UsageCount { count: sign, duration_ms: sign * counted.duration_ms, ..UsageCount::default() };
        let record = UsageRecord { at: counted.at, key, count, once: None };
        if live {
            self.ledger.add(&record).await
        } else {
            self.ledger.count(&record).await
        }
    }

    async fn count(&self, run: &Run, now: DateTime<Utc>, live: bool) -> Result<()> {
        let Some(outcome) = outcome(run).filter(|_| run.kind != RunKind::Job) else { return Ok(()) };
        // Of all its attempts.
        let tokens = |name| run.trace_data.get("token_usage").and_then(|used| used.get(name)?.as_i64());
        let counted = Counted {
            at: now,
            outcome: outcome.to_owned(),
            duration_ms: (now - run.created_at).num_milliseconds().max(0),
            input_tokens: tokens("input_tokens").unwrap_or_default(),
            output_tokens: tokens("output_tokens").unwrap_or_default(),
        };
        let values = &self.ledger.values;
        let first = values.set_once(COUNTED, &run.id, json!(counted), Some(REMEMBERED)).await?;
        let before: Option<Counted> = match first {
            true => None,
            false => values.get(COUNTED, &run.id).await?.and_then(|value| serde_json::from_value(value).ok()),
        };
        let same = |b: &Counted| {
            b.outcome == counted.outcome
                && b.input_tokens == counted.input_tokens
                && b.output_tokens == counted.output_tokens
        };
        if before.as_ref().is_some_and(same) || (!live && !first) {
            return Ok(());
        }
        if !first {
            values.set(COUNTED, &run.id, json!(counted), Some(REMEMBERED)).await?;
        }
        if let Some(before) = &before {
            self.add_run(run, before, -1, live).await?;
        }
        self.add_run(run, &counted, 1, live).await?;
        let (input, output) = before.map_or((0, 0), |b| (b.input_tokens, b.output_tokens));
        let count = UsageCount {
            input_tokens: counted.input_tokens - input,
            output_tokens: counted.output_tokens - output,
            ..UsageCount::default()
        };
        self.ledger.count(&UsageRecord { at: now, key: Self::key(run, UsageKind::Llm), count, once: None }).await
    }

    /// Count the runs that ended before there was a ledger, once. The run list
    /// has no tokens, so those stay unknown.
    pub(crate) async fn backfill(&self, runs: &dyn RunStore) -> Result<u64> {
        if self.ledger.is_backfilled().await? {
            return Ok(0);
        }
        let horizon = Utc::now() - BACKFILL;
        let statuses = [RunStatus::Completed, RunStatus::Failed, RunStatus::Cancelled, RunStatus::Rejected];
        let (mut seen, mut since) = (0, horizon);
        'pages: for offset in (0..BACKFILL_MAX).step_by(PAGE as usize) {
            let filter = RunFilter { statuses: statuses.to_vec(), limit: PAGE, offset, ..RunFilter::default() };
            let (page, _) = runs.list(&filter).await?;
            for run in &page {
                if run.created_at < horizon {
                    break 'pages;
                }
                self.count(run, run.updated_at, false).await?;
                seen += 1;
            }
            if page.len() < PAGE as usize {
                break;
            }
            if offset + PAGE >= BACKFILL_MAX {
                // There are more than are counted.
                since = page.last().map_or(horizon, |run| run.created_at);
            }
        }
        self.ledger.backfilled(since).await?;
        Ok(seen)
    }
}

#[async_trait]
impl RunListener for RunUsage {
    async fn ended(&self, run: &Run) -> Result<()> {
        self.count(run, Utc::now(), true).await
    }
}

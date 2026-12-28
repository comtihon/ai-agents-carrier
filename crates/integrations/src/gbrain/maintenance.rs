//! Running one maintenance phase of gbrain in bounded batches.

use std::time::Duration;

use carrier_core::{json, Error, Object, Value};
use serde::{Deserialize, Serialize};

use super::client::{BrainCall, BrainClient, BrainError};
use crate::shared::json::text;
use crate::shared::signature::idempotency_key;

pub(super) const DEFAULT_MAX_BATCHES: u64 = 50;
/// Tries of one batch while gbrain's cycle lock is held.
const MAX_BUSY_RETRIES: u32 = 20;
const MAX_BUSY_WAIT: f64 = 60.0;

/// What to run.
#[derive(Debug, Clone, Default)]
pub(super) struct Phase {
    pub phase: String,
    /// Distinguishes this step of this run.
    pub key_prefix: String,
    pub source_id: Option<String>,
    pub max_items: Option<u64>,
    pub max_usd_per_batch: Option<f64>,
    /// For all batches together: none starts once it is spent.
    pub max_usd: Option<f64>,
    pub max_batches: u64,
    pub until_done: bool,
    pub dry_run: bool,
}

/// Why it ended before gbrain was done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Stopped {
    MaxUsd,
    MaxBatches,
    /// gbrain named nothing to go on from; asking again would start over.
    NoCursor,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Stats {
    pub processed: i64,
    pub written: i64,
    pub skipped: i64,
    pub errors: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Outcome {
    pub phase: String,
    pub done: bool,
    pub batches: u64,
    pub cursor: Option<String>,
    pub stats: Stats,
    pub spent_usd: f64,
    pub busy_waits: u32,
    pub stopped: Option<Stopped>,
}

/// How far a phase got when it stopped asking.
#[derive(Debug)]
pub(super) enum Pass {
    Ended(Outcome),
    /// `idle`: gbrain refused before it did any batch. Not when it is unknown
    /// what became of one, such as after a timeout.
    Failed {
        error: Error,
        idle: bool,
    },
    /// gbrain's cycle lock is held: go on after this time.
    Busy(Duration, Progress),
}

/// Scratch of the step while it waits for the lock.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Progress {
    outcome: Outcome,
    /// Refusals of the current batch in a row.
    busy: u32,
}

impl Progress {
    /// Whether no batch was done yet.
    pub fn is_idle(&self) -> bool {
        self.outcome.batches == 0
    }
}

impl Outcome {
    fn add(&mut self, result: &Value) {
        let count = |name: &str| result["stats"][name].as_f64().map_or(0, |n| n as i64);
        self.batches += 1;
        self.stats.processed += count("processed");
        self.stats.written += count("written");
        self.stats.skipped += count("skipped");
        self.stats.errors += count("errors");
        let spent = self.spent_usd + result["spent_usd"].as_f64().unwrap_or_default();
        self.spent_usd = (spent * 1e6).round() / 1e6;
        self.cursor = Some(text(&result["next_cursor"])).filter(|c| !c.is_empty());
        self.done = result["done"] == true;
    }
}

impl Phase {
    fn batch(&self, so_far: &Outcome) -> Object {
        let left = self.max_usd.map(|max| (max - so_far.spent_usd).max(0.0));
        let budget = match (self.max_usd_per_batch, left) {
            (Some(batch), Some(left)) => Some(batch.min(left)),
            (batch, left) => batch.or(left),
        };
        let cursor = so_far.cursor.as_deref();
        let source = self.source_id.as_deref().unwrap_or_default();
        let key = idempotency_key(&[&self.key_prefix, &self.phase, source, cursor.unwrap_or_default()]);
        [
            ("phase", json!(self.phase)),
            ("source_id", json!(self.source_id)),
            ("cursor", json!(cursor)),
            ("max_items", json!(self.max_items)),
            ("max_usd", json!(budget)),
            ("dry_run", json!(self.dry_run.then_some(true))),
            ("idempotency_key", json!(key)),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
    }

    /// Ask for batch after batch, going on from `progress`. A step that was cut
    /// off repeats batches with the same keys, so gbrain does no work twice.
    pub async fn run(&self, client: &BrainClient, options: BrainCall<'_>, progress: Progress) -> Pass {
        let Progress { mut outcome, mut busy } = progress;
        outcome.phase.clone_from(&self.phase);
        loop {
            if self.max_usd.is_some_and(|max| outcome.spent_usd >= max) {
                outcome.stopped = Some(Stopped::MaxUsd);
                break;
            }
            let result = match client.call("run_maintenance", &self.batch(&outcome), options).await {
                Err(error) if error.code.as_deref() == Some("maintenance_busy") && busy < MAX_BUSY_RETRIES => {
                    busy += 1;
                    outcome.busy_waits += 1;
                    return Pass::Busy(busy_wait(&error), Progress { outcome, busy });
                }
                Err(BrainError { error, .. }) => {
                    let idle = outcome.batches == 0 && !error.is_transient();
                    return Pass::Failed { error, idle };
                }
                Ok(result) => result,
            };
            busy = 0;
            if !result.is_object() {
                let error = "gbrain answered run_maintenance with something else than an object";
                return Pass::Failed { error: Error::Upstream(error.into()), idle: false };
            }
            outcome.add(&result);
            if outcome.done || !self.until_done {
                break;
            }
            if outcome.cursor.is_none() {
                outcome.stopped = Some(Stopped::NoCursor);
                break;
            }
            if outcome.batches >= self.max_batches.max(1) {
                outcome.stopped = Some(Stopped::MaxBatches);
                break;
            }
        }
        Pass::Ended(outcome)
    }
}

fn busy_wait(error: &BrainError) -> Duration {
    let millis = error.data.get("retry_after_ms").and_then(Value::as_f64).filter(|ms| *ms > 0.0).unwrap_or(5000.0);
    Duration::from_secs_f64((millis / 1000.0).clamp(0.5, MAX_BUSY_WAIT))
}

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::ports::{MaintenanceJob, RunStore, UsageKind};
use carrier_core::{json, Object, Result, Value};
use chrono::{Days, Months, NaiveDate, Utc};
use futures::{stream, StreamExt, TryStreamExt};

use crate::bucket::Tier;
use crate::runs::RunUsage;
use crate::Ledger;

/// Days the counters per hour are kept: the longest period and some more.
const HOURS_KEPT: u64 = 35;
/// Months the counters per day are kept.
const DAYS_KEPT: u32 = 13;
/// How long the sweep may have been off without leaving anything behind.
const LATE_DAYS: u64 = 60;
const LATE_MONTHS: u32 = 12;
const AT_ONCE: usize = 8;

/// Deletes counters past their retention. The first pass also counts the runs
/// from before there were any.
pub struct UsageSweep {
    ledger: Arc<Ledger>,
    runs: Arc<dyn RunStore>,
}

impl UsageSweep {
    pub fn new(ledger: Arc<Ledger>, runs: Arc<dyn RunStore>) -> Self {
        Self { ledger, runs }
    }

    fn expired(today: NaiveDate) -> impl Iterator<Item = String> {
        let days = (HOURS_KEPT + 1..=HOURS_KEPT + LATE_DAYS)
            .filter_map(move |n| Some((Tier::Hour, today.checked_sub_days(Days::new(n))?)));
        let months = (DAYS_KEPT + 1..=DAYS_KEPT + LATE_MONTHS)
            .filter_map(move |n| Some((Tier::Day, today.checked_sub_months(Months::new(n))?)));
        days.chain(months).flat_map(|(tier, date)| UsageKind::ALL.map(|kind| tier.slot(kind, date)))
    }

    async fn clear(&self, slot: String) -> Result<u64> {
        let found = self.ledger.buckets.find(Object::from_iter([("slot".to_owned(), slot.into())])).await?;
        let mut deleted = 0;
        for bucket in &found {
            deleted += u64::from(self.ledger.buckets.delete(&bucket.id).await?);
        }
        Ok(deleted)
    }
}

#[async_trait]
impl MaintenanceJob for UsageSweep {
    fn name(&self) -> &'static str {
        "usage.sweep"
    }

    fn description(&self) -> &'static str {
        "Delete usage statistics past their retention"
    }

    async fn run(&self, _: Object) -> Result<Value> {
        let counted = RunUsage::new(Arc::clone(&self.ledger)).backfill(&*self.runs).await?;
        let slots = stream::iter(Self::expired(Utc::now().date_naive()));
        let cleared = slots.map(|slot| self.clear(slot)).buffer_unordered(AT_ONCE);
        let deleted: u64 = cleared.try_fold(0, |sum, n| async move { Ok(sum + n) }).await?;
        Ok(json!({ "deleted": deleted, "earlier_runs_counted": counted }))
    }
}

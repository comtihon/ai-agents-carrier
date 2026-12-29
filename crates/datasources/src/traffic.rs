//! Counts the bytes that go to and come from data sources.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use carrier_core::ports::{UsageCount, UsageKey, UsageKind, UsageLog, UsageRecord};

/// For whom an operation runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Purpose {
    pub workflow_id: Option<String>,
}

/// Traffic of one operation, with all the requests it takes.
#[derive(Debug, Default)]
pub(crate) struct Traffic {
    received: AtomicU64,
    written: AtomicU64,
    requests: AtomicU64,
}

impl Traffic {
    /// A request goes out. Its body counts only when the operation writes: a
    /// query is no data.
    pub fn sent(&self, body: usize, writes: bool) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        if writes {
            self.written.fetch_add(body as u64, Ordering::Relaxed);
        }
    }

    pub fn received(&self, body: usize) {
        self.received.fetch_add(body as u64, Ordering::Relaxed);
    }
}

/// Reports the traffic of an operation when it is over, however it ended.
pub(crate) async fn report(log: &Arc<dyn UsageLog>, traffic: &Traffic, source: &str, purpose: &Purpose, failed: bool) {
    // All of it came from the cache.
    if traffic.requests.load(Ordering::Relaxed) == 0 {
        return;
    }
    let bytes = |counter: &AtomicU64| i64::try_from(counter.load(Ordering::Relaxed)).unwrap_or(i64::MAX);
    let key = UsageKey {
        kind: UsageKind::Datasource,
        source_id: Some(source.to_owned()),
        workflow_id: purpose.workflow_id.clone(),
        outcome: Some(if failed { "failed" } else { "succeeded" }.to_owned()),
        ..UsageKey::default()
    };
    let count =
        UsageCount { bytes_in: bytes(&traffic.received), bytes_out: bytes(&traffic.written), ..UsageCount::once() };
    log.record(UsageRecord::now(key, count)).await;
}

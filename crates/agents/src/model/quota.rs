use carrier_core::model::Document;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::limits::{LimitKind, UsageLimit};
use crate::text::clip;

/// A step waiting for a runtime's quota.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaEntry {
    pub run_id: String,
    pub step_id: String,
    /// When the run first waited: it keeps its place when it waits again.
    pub enqueued_at: DateTime<Utc>,
    /// Resumes in a row that did not take place.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempts: u32,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a reference
pub(super) fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl QuotaEntry {
    pub fn new(run_id: &str, step_id: &str, since: DateTime<Utc>) -> Self {
        Self { run_id: run_id.into(), step_id: step_id.into(), enqueued_at: since, attempts: 0 }
    }

    pub fn is(&self, run_id: &str, step_id: &str) -> bool {
        self.run_id == run_id && self.step_id == step_id
    }
}

/// A runtime out of quota and the steps waiting for it, one per quota key.
///
/// The quota is back when the reported reset has passed, when the owner says
/// so, or when a probe got through. Without a reset time one step goes first
/// as that probe (`active`); once it was answered, the rest follow.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaLock {
    pub id: String,
    /// `None`: not limited any more, the queue drains.
    #[serde(default)]
    pub locked_until: Option<DateTime<Utc>>,
    #[serde(default)]
    pub kind: LimitKind,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub resets_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub since: Option<DateTime<Utc>>,
    /// How often a resumed run hit the limit again.
    #[serde(default)]
    pub probes: u32,
    #[serde(default)]
    pub active: Option<QuotaEntry>,
    /// The quota is known to be back: release everyone instead of probing.
    #[serde(default)]
    pub confirmed: bool,
    /// By [`QuotaEntry::enqueued_at`].
    #[serde(default)]
    pub queue: Vec<QuotaEntry>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

impl QuotaLock {
    pub fn new(key: &str, now: DateTime<Utc>) -> Self {
        Self {
            id: key.into(),
            locked_until: None,
            kind: LimitKind::default(),
            message: String::new(),
            resets_at: None,
            since: Some(now),
            probes: 0,
            active: None,
            confirmed: false,
            queue: Vec::new(),
            updated_at: Some(now),
        }
    }

    pub fn limited(&self, now: DateTime<Utc>) -> bool {
        self.locked_until.is_some_and(|until| until > now)
    }

    /// Whether the step may use the runtime without queueing.
    pub fn admits(&self, run_id: &str, step_id: &str, now: DateTime<Utc>) -> bool {
        match &self.active {
            Some(active) => active.is(run_id, step_id),
            None => self.queue.is_empty() && !self.limited(now),
        }
    }

    /// The head of the queue may be resumed.
    pub fn due(&self, now: DateTime<Utc>) -> bool {
        self.active.is_none() && !self.queue.is_empty() && !self.limited(now)
    }

    /// Everyone queued may be resumed, not just a probe.
    pub fn releases_all(&self, now: DateTime<Utc>) -> bool {
        self.due(now) && (self.confirmed || self.resets_at.is_some())
    }

    /// Nothing left to remember.
    pub fn idle(&self, now: DateTime<Utc>) -> bool {
        self.active.is_none() && self.queue.is_empty() && !self.limited(now)
    }

    /// As good as absent.
    pub(crate) fn empty(&self) -> bool {
        self.active.is_none() && self.queue.is_empty() && self.locked_until.is_none()
    }

    /// Queue `entry` once, at its place.
    pub(crate) fn enqueue(&mut self, entry: QuotaEntry) {
        self.queue.retain(|e| !e.is(&entry.run_id, &entry.step_id));
        self.queue.push(entry);
        self.queue.sort_by(|a, b| (a.enqueued_at, &a.run_id, &a.step_id).cmp(&(b.enqueued_at, &b.run_id, &b.step_id)));
    }

    pub(crate) fn limit(&mut self, limit: &UsageLimit, now: DateTime<Utc>) {
        self.locked_until = Some(limit.resume_at);
        self.kind = limit.kind;
        self.message = clip(&limit.message, 500).to_owned();
        self.resets_at = limit.resets_at;
        self.confirmed = false;
        self.updated_at = Some(now);
    }

    /// The step uses the runtime no more, or waits no more; whether it was the
    /// probe.
    pub(crate) fn forget(&mut self, run_id: &str, step_id: &str) -> bool {
        self.queue.retain(|e| !e.is(run_id, step_id));
        let was_active = self.active.as_ref().is_some_and(|a| a.is(run_id, step_id));
        if was_active {
            self.active = None;
        }
        was_active
    }
}

impl Document for QuotaLock {
    const COLLECTION: &'static str = "quota_locks";
    const KIND: &'static str = "quota lock";
    fn id(&self) -> &str {
        &self.id
    }
}

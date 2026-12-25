//! What a step does when its runtime is out of quota.
//!
//! With `fail_on_quota` the step fails. Otherwise it suspends: nothing waits
//! for it, it is an entry on the runtime's [`QuotaLock`] and a checkpoint. The
//! lock only knows who waits. When the quota is back every waiting step is
//! resumed at once, in the order they first waited, and the runtime's
//! concurrency limit decides how many run at a time.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::interrupt::Resume;
use carrier_core::model::{RunPause, RunStatus};
use carrier_core::ports::{MaintenanceJob, Repository, RunResumer};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, TimeDelta, Utc};

use crate::limits::{LimitKind, UsageLimit};
use crate::model::{edit, edit_or_insert, QuotaEntry, QuotaLock};

/// Failed resumes in a row before a step goes to the end of its queue.
const MAX_ATTEMPTS: u32 = 5;

/// Whether a runtime made of several accounts can take work although a lock
/// says one of them is out of quota.
#[async_trait]
pub trait Capacity: Send + Sync {
    /// `key` is a quota key; false for a runtime that is no pool.
    async fn has_capacity(&self, key: &str) -> Result<bool>;
}

/// A step that wants to use a runtime.
#[derive(Debug, Clone, Copy)]
pub struct Claim<'a> {
    pub key: &'a str,
    pub run_id: &'a str,
    pub step_id: &'a str,
    /// When it first waited for this quota.
    pub since: Option<DateTime<Utc>>,
    pub fail_on_quota: bool,
}

/// What the step does now.
#[derive(Debug, Clone, PartialEq)]
pub enum Admission {
    Proceed,
    /// Suspend; the queue resumes the step.
    Wait(Box<RunPause>),
    /// Fail with this message.
    Refused(String),
}

/// Tells the time.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The queue of every runtime that is out of quota.
#[derive(Clone)]
pub struct QuotaQueue {
    locks: Arc<dyn Repository<QuotaLock>>,
    capacity: Arc<dyn Capacity>,
    clock: Clock,
}

impl QuotaQueue {
    pub fn new(locks: Arc<dyn Repository<QuotaLock>>, capacity: Arc<dyn Capacity>) -> Self {
        Self { locks, capacity, clock: Arc::new(Utc::now) }
    }

    /// Limits pass by `clock` instead of the system's.
    #[must_use]
    pub fn with_clock(self, clock: Clock) -> Self {
        Self { clock, ..self }
    }

    /// The time by which limits pass. Who waits for one reads it here, too.
    pub fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    pub async fn list(&self) -> Result<Vec<QuotaLock>> {
        let mut locks = self.locks.list().await?;
        locks.retain(|lock| !lock.empty());
        Ok(locks)
    }

    async fn has_capacity(&self, key: &str) -> bool {
        self.capacity.has_capacity(key).await.unwrap_or_else(|error| {
            tracing::debug!(key, %error, "capacity of a runtime could not be read");
            false
        })
    }

    /// Before the step uses its runtime.
    pub async fn admit(&self, claim: Claim<'_>) -> Result<Admission> {
        let now = self.now();
        let Some(lock) = self.locks.get(claim.key).await? else { return Ok(Admission::Proceed) };
        let limited = lock.limited(now);
        if lock.admits(claim.run_id, claim.step_id, now) || (limited && self.has_capacity(claim.key).await) {
            return Ok(Admission::Proceed);
        }
        if claim.fail_on_quota {
            if !limited {
                // The quota is back: only those who waited have a queue to respect.
                return Ok(Admission::Proceed);
            }
            let until = lock.locked_until.map(|at| at.to_rfc3339()).unwrap_or_default();
            return Ok(Admission::Refused(format!(
                "[step '{}'] runtime '{}' is out of quota ({}) until {until}; the workflow has fail_on_quota on, so \
                 the run fails instead of waiting",
                claim.step_id,
                claim.key,
                reason(&lock)
            )));
        }
        let entry = QuotaEntry::new(claim.run_id, claim.step_id, claim.since.unwrap_or(now));
        let lock = edit_or_insert(
            &*self.locks,
            claim.key,
            || QuotaLock::new(claim.key, now),
            |lock| {
                let queued = lock.queue.iter().any(|e| e.is(claim.run_id, claim.step_id));
                if !queued {
                    lock.enqueue(entry.clone());
                }
                !queued
            },
        )
        .await?;
        tracing::info!(
            run = claim.run_id,
            step = claim.step_id,
            key = claim.key,
            "queued behind a runtime out of quota"
        );
        Ok(Admission::Wait(Box::new(pause(claim, &lock, now))))
    }

    /// The runtime answered with a usage limit.
    pub async fn hit(&self, claim: Claim<'_>, limit: &UsageLimit) -> Result<Admission> {
        let now = self.now();
        let lock = edit_or_insert(
            &*self.locks,
            claim.key,
            || QuotaLock::new(claim.key, now),
            |lock| {
                lock.limit(limit, now);
                let earlier = lock.queue.iter().chain(&lock.active).find(|e| e.is(claim.run_id, claim.step_id));
                let since = earlier.map(|e| e.enqueued_at).or(claim.since).unwrap_or(now);
                if lock.forget(claim.run_id, claim.step_id) {
                    lock.probes += 1;
                }
                if !claim.fail_on_quota {
                    lock.enqueue(QuotaEntry::new(claim.run_id, claim.step_id, since));
                }
                true
            },
        )
        .await?;
        if claim.fail_on_quota {
            return Ok(Admission::Refused(format!(
                "[step '{}'] runtime '{}' is out of quota ({}); the workflow has fail_on_quota on, so the run fails \
                 instead of waiting",
                claim.step_id,
                claim.key,
                reason(&lock)
            )));
        }
        tracing::info!(run = claim.run_id, step = claim.step_id, key = claim.key, until = %limit.resume_at, "parked, runtime out of quota");
        Ok(Admission::Wait(Box::new(pause(claim, &lock, now))))
    }

    /// The step used the runtime and is over. `answered`: the runtime did its
    /// work, so if this was the probe the whole queue may go on the next pass.
    pub async fn done(&self, key: &str, run_id: &str, step_id: &str, answered: bool) -> Result<()> {
        let now = self.now();
        edit(&*self.locks, key, |lock| {
            let waited = lock.queue.iter().any(|e| e.is(run_id, step_id));
            let probe = lock.forget(run_id, step_id);
            if probe && answered {
                // A limit someone else hit meanwhile stays.
                if !lock.limited(now) {
                    lock.locked_until = None;
                    lock.confirmed = true;
                }
                lock.probes = 0;
            }
            probe || waited
        })
        .await?;
        self.clear_idle(key).await
    }

    /// Forget everything about a runtime nobody waits for. Emptied, not
    /// deleted: a step that queues at the same moment would be lost.
    async fn clear_idle(&self, key: &str) -> Result<()> {
        let now = self.now();
        let clear = |lock: &mut QuotaLock| {
            let used = lock.idle(now) && !lock.empty();
            if used {
                *lock = QuotaLock { since: None, ..QuotaLock::new(key, now) };
            }
            used
        };
        edit(&*self.locks, key, clear).await.map(drop)
    }

    /// The owner says the runtime has quota again; false without such a lock.
    pub async fn unlock(&self, key: &str) -> Result<bool> {
        let now = self.now();
        let mut locked = false;
        edit(&*self.locks, key, |lock| {
            locked = !lock.empty();
            if locked {
                lock.locked_until = Some(now);
                lock.confirmed = true;
                lock.updated_at = Some(now);
            }
            locked
        })
        .await?;
        Ok(locked)
    }
}

fn reason(lock: &QuotaLock) -> String {
    let kind = || match lock.kind {
        LimitKind::UsageLimit => "usage limit",
        LimitKind::RateLimited => "rate limited",
        LimitKind::CreditsExhausted => "out of credits",
    };
    if lock.message.is_empty() {
        kind().into()
    } else {
        lock.message.clone()
    }
}

fn pause(claim: Claim<'_>, lock: &QuotaLock, now: DateTime<Utc>) -> RunPause {
    RunPause {
        reason: "usage_limit".into(),
        step_id: claim.step_id.into(),
        key: Some(claim.key.into()),
        job_ids: Vec::new(),
        agent_id: None,
        message: reason(lock),
        resets_at: lock.resets_at,
        resume_at: lock.locked_until.unwrap_or(now),
        since: claim.since.unwrap_or(now),
        waits: 1,
    }
}

/// Resumes the steps whose runtime has quota again (`quota.queue`).
pub struct QuotaRelease {
    queue: QuotaQueue,
    runs: Arc<dyn RunResumer>,
}

/// What came of resuming one entry.
enum Resumed {
    Yes,
    /// The step does not wait (yet, or any more) although its run goes on.
    Busy,
    /// The run is over.
    Gone,
    Failed,
}

impl QuotaRelease {
    pub fn new(queue: QuotaQueue, runs: Arc<dyn RunResumer>) -> Self {
        Self { queue, runs }
    }

    /// Credits were added: resume everyone waiting for `key` now.
    pub async fn resume_now(&self, key: &str) -> Result<bool> {
        if !self.queue.unlock(key).await? {
            return Ok(false);
        }
        tracing::info!(key, "lock lifted by hand, resuming its queue");
        self.advance(key).await?;
        Ok(true)
    }

    async fn is_over(&self, run_id: &str) -> Result<bool> {
        Ok(self.runs.status(run_id).await?.is_none_or(RunStatus::is_terminal))
    }

    async fn resume(&self, entry: &QuotaEntry) -> Resumed {
        match self.runs.resume(&entry.run_id, Some(&entry.step_id), Resume::QuotaAvailable).await {
            Ok(()) => Resumed::Yes,
            Err(Error::NotFound(_)) => Resumed::Gone,
            Err(Error::Conflict(_)) => match self.is_over(&entry.run_id).await {
                Ok(true) => Resumed::Gone,
                Ok(false) => Resumed::Busy,
                Err(_) => Resumed::Failed,
            },
            Err(error) => {
                tracing::error!(run = entry.run_id, step = entry.step_id, %error, "resuming a run after a usage limit failed");
                Resumed::Failed
            }
        }
    }

    /// Resume what may go on one runtime; how many steps were resumed.
    pub async fn advance(&self, key: &str) -> Result<u32> {
        let locks = &*self.queue.locks;
        let Some(lock) = locks.get(key).await? else { return Ok(0) };
        for entry in lock.queue.iter().chain(&lock.active) {
            if self.is_over(&entry.run_id).await? {
                edit(locks, key, |l| {
                    l.forget(&entry.run_id, &entry.step_id);
                    true
                })
                .await?;
            }
        }
        let mut resumed = 0;
        let now = self.queue.now();
        match locks.get(key).await? {
            // A probe that was never resumed, or parked without saying so.
            Some(QuotaLock { active: Some(probe), .. }) => {
                resumed += u32::from(matches!(self.resume(&probe).await, Resumed::Yes));
            }
            Some(lock) if lock.releases_all(now) => {
                for entry in &lock.queue {
                    resumed += u32::from(self.release(key, entry, false).await?);
                }
            }
            Some(lock) if lock.due(now) => {
                for entry in &lock.queue {
                    if self.release(key, entry, true).await? {
                        resumed += 1;
                        break;
                    }
                }
            }
            _ => {}
        }
        self.queue.clear_idle(key).await?;
        Ok(resumed)
    }

    /// Take `entry` off the queue and resume it, or put it back.
    async fn release(&self, key: &str, entry: &QuotaEntry, probe: bool) -> Result<bool> {
        let locks = &*self.queue.locks;
        let mut claimed = false;
        edit(locks, key, |lock| {
            claimed = lock.due(self.queue.now()) && lock.queue.iter().any(|e| e.is(&entry.run_id, &entry.step_id));
            if claimed {
                lock.forget(&entry.run_id, &entry.step_id);
                lock.active = probe.then(|| entry.clone());
            }
            claimed
        })
        .await?;
        if !claimed {
            return Ok(false);
        }
        let outcome = self.resume(entry).await;
        let mut entry = QuotaEntry { attempts: entry.attempts + 1, ..entry.clone() };
        let last = entry.attempts >= MAX_ATTEMPTS;
        match outcome {
            Resumed::Yes => return Ok(true),
            Resumed::Gone => {}
            // On its way to suspending, or it no longer needs the runtime. A
            // few passes tell which.
            Resumed::Busy if last => {
                edit(locks, key, |l| l.forget(&entry.run_id, &entry.step_id)).await?;
                return Ok(false);
            }
            Resumed::Busy | Resumed::Failed => {}
        }
        edit_or_insert(
            locks,
            key,
            || QuotaLock::new(key, self.queue.now()),
            |lock| {
                // Resumed by someone else and waiting again: that entry is newer.
                let waits_again = lock.queue.iter().any(|e| e.is(&entry.run_id, &entry.step_id));
                lock.active.take_if(|a| a.is(&entry.run_id, &entry.step_id));
                if matches!(outcome, Resumed::Gone) || waits_again {
                    return true;
                }
                if last {
                    tracing::error!(
                        key,
                        run = entry.run_id,
                        "could not be resumed {MAX_ATTEMPTS} times, moved to the end of the queue"
                    );
                    let after_last = lock.queue.last().map(|e| e.enqueued_at + TimeDelta::milliseconds(1));
                    entry.enqueued_at = after_last.unwrap_or(entry.enqueued_at).max(self.queue.now());
                    entry.attempts = 0;
                }
                // Releasing everyone must stay possible for those not yet tried.
                lock.confirmed |= !probe;
                lock.enqueue(entry.clone());
                true
            },
        )
        .await?;
        Ok(false)
    }
}

#[async_trait]
impl MaintenanceJob for QuotaRelease {
    fn name(&self) -> &'static str {
        "quota.queue"
    }

    fn description(&self) -> &'static str {
        "Resume the runs whose agent or LLM has quota again"
    }

    async fn run(&self, _: Object) -> Result<Value> {
        let (mut resumed, mut failed) = (0, Vec::new());
        for lock in self.queue.list().await? {
            match self.advance(&lock.id).await {
                Ok(n) => resumed += n,
                Err(error) => {
                    tracing::error!(key = lock.id, %error, "advancing a quota queue failed");
                    failed.push(lock.id);
                }
            }
        }
        Ok(json!({ "resumed": resumed, "failed": failed }))
    }
}

#[cfg(test)]
mod tests;

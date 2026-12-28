//! A step's places in the quota queues of the runtimes and the LLM it uses.
//!
//! Places are held in the name of the workflow's run and the dynamic step, not
//! of a job run: that is who [`carrier_agents::quota::QuotaRelease`] resumes.

use std::collections::BTreeSet;

use carrier_agents::limits::UsageLimit;
use carrier_agents::quota::{Admission, Claim, QuotaQueue};
use carrier_core::model::RunPause;
use carrier_core::Result;
use chrono::{DateTime, Utc};

/// Whether a runtime may be used now.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Entry {
    Open,
    /// The step is queued; it is resumed when it is its turn.
    Queued(Box<RunPause>),
    Refused(String),
}

pub(crate) struct StepQuota {
    queue: QuotaQueue,
    run_id: String,
    step_id: String,
    fail_on_quota: bool,
    /// When the step first waited: its place in every queue.
    since: Option<DateTime<Utc>>,
    /// Keys it may hold or wait for.
    touched: BTreeSet<String>,
}

impl StepQuota {
    /// `since`: when it first waited, if it does already. `keys`: what it may
    /// have used before a restart.
    pub fn new(
        queue: QuotaQueue,
        run_id: &str,
        step_id: &str,
        fail_on_quota: bool,
        since: Option<DateTime<Utc>>,
        keys: impl IntoIterator<Item = String>,
    ) -> Self {
        let touched = keys.into_iter().collect();
        Self { queue, run_id: run_id.into(), step_id: step_id.into(), fail_on_quota, since, touched }
    }

    pub fn now(&self) -> DateTime<Utc> {
        self.queue.now()
    }

    pub fn since(&self) -> Option<DateTime<Utc>> {
        self.since
    }

    fn claim<'a>(&'a self, key: &'a str) -> Claim<'a> {
        Claim {
            key,
            run_id: &self.run_id,
            step_id: &self.step_id,
            since: self.since,
            fail_on_quota: self.fail_on_quota,
        }
    }

    fn entry(&mut self, key: &str, admission: Admission) -> Entry {
        match admission {
            Admission::Proceed => Entry::Open,
            Admission::Refused(message) => Entry::Refused(message),
            Admission::Wait(pause) => {
                self.touched.insert(key.to_owned());
                self.since = self.since.or(Some(pause.since));
                Entry::Queued(pause)
            }
        }
    }

    /// Before something uses `key`; queues the step when it may not.
    pub async fn admit(&mut self, key: &str) -> Result<Entry> {
        let mut admission = self.queue.admit(self.claim(key)).await?;
        if matches!(admission, Admission::Wait(_)) && self.is_next(key).await? {
            // The queue resumes only steps that are suspended. This one works
            // on other jobs, so it takes its turn itself.
            self.queue.done(key, &self.run_id, &self.step_id, false).await?;
            admission = Admission::Proceed;
        }
        Ok(self.entry(key, admission))
    }

    async fn is_next(&self, key: &str) -> Result<bool> {
        let now = self.now();
        let lock = self.queue.list().await?.into_iter().find(|lock| lock.id == key);
        let first = |lock: &carrier_agents::model::QuotaLock| {
            lock.queue.first().is_some_and(|entry| entry.is(&self.run_id, &self.step_id))
        };
        Ok(lock.is_some_and(|lock| lock.releases_all(now) || (lock.due(now) && first(&lock))))
    }

    /// `key` answered with a usage limit.
    pub async fn hit(&mut self, key: &str, limit: &UsageLimit) -> Result<Entry> {
        self.touched.insert(key.to_owned());
        let admission = self.queue.hit(self.claim(key), limit).await?;
        Ok(self.entry(key, admission))
    }

    /// Something of this step used `key`; `answered` proves that it has quota.
    pub async fn done(&mut self, key: &str, answered: bool) -> Result<()> {
        self.queue.done(key, &self.run_id, &self.step_id, answered).await
    }

    /// Give up places in the queues of runtimes nothing needs any more.
    pub async fn keep_only(&mut self, needed: &BTreeSet<String>) -> Result<()> {
        let unused: Vec<String> = self.touched.difference(needed).cloned().collect();
        for key in unused {
            self.done(&key, false).await?;
            self.touched.remove(&key);
        }
        Ok(())
    }
}

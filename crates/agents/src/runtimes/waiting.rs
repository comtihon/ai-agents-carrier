//! Waits that hold nothing in the process: they are on the task's record, and
//! whoever looks at the task next goes on from there.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::{json, live, Result, Value};
use chrono::{DateTime, Utc};

use super::{Assignment, Desk};
use crate::concurrency::{Queued, Slot};
use crate::model::{edit, AgentTaskRecord, TaskStatus, TaskWait, WaitKind};
use crate::progress::Notes;

/// How often a machine that is not there is looked for.
pub(crate) const LOOK_FOR_MACHINE: Duration = Duration::from_secs(3);

/// The state key, before the step's id, that shows a wait on the run.
const fn note_of(kind: WaitKind) -> &'static str {
    match kind {
        WaitKind::Slot => live::QUEUE_WAIT,
        WaitKind::Machine | WaitKind::Elsewhere => live::RUNNER_WAIT,
        WaitKind::Pool => live::POOL_WAIT,
    }
}

/// Whether a wait since `since` has lasted `limit`.
pub(crate) fn is_over(since: DateTime<Utc>, limit: Duration) -> bool {
    (Utc::now() - since).to_std().is_ok_and(|waited| waited >= limit)
}

impl Desk {
    /// Have the task wait for `kind`, and since when it does. `line` is said
    /// when the wait begins; `shown` is kept up to date on the run.
    pub(crate) async fn wait(
        &self,
        job: &Assignment,
        kind: WaitKind,
        line: &str,
        mut shown: Value,
    ) -> Result<DateTime<Utc>> {
        let before = self.record(job).await?.wait;
        let same = before.as_ref().filter(|wait| wait.kind == kind);
        let since = same.map_or_else(Utc::now, |wait| wait.since);
        shown["since"] = json!(since);
        if same.is_some_and(|wait| wait.shown == shown) {
            return Ok(since);
        }
        if same.is_none() {
            job.notes.add(line).await;
        }
        let wait = TaskWait { kind, since, shown: shown.clone() };
        self.update(job, |record| {
            record.status = TaskStatus::Working;
            record.wait = Some(wait.clone());
        })
        .await?;
        if let Some(old) = before.filter(|old| note_of(old.kind) != note_of(kind)) {
            job.notes.set(note_of(old.kind), None).await;
        }
        job.notes.set(note_of(kind), Some(shown)).await;
        Ok(since)
    }

    /// Whatever the task waited for is there, or not waited for any more.
    pub(crate) async fn waited(&self, job: &Assignment) -> Result<Option<WaitKind>> {
        let Some(wait) = self.record(job).await?.wait else { return Ok(None) };
        self.update(job, |record| record.wait = None).await?;
        job.notes.set(note_of(wait.kind), None).await;
        Ok(Some(wait.kind))
    }

    /// [`Self::waited`] for a task nobody works on now.
    pub(crate) async fn forget_wait(&self, record: &AgentTaskRecord) -> Result<()> {
        let Some(wait) = &record.wait else { return Ok(()) };
        let clear = |record: &mut AgentTaskRecord| record.wait.take().is_some();
        edit(&*self.tasks, &record.id, clear).await?;
        let notes = Notes::new(Arc::clone(&self.runs), &record.run_id, &record.step_id);
        notes.set(note_of(wait.kind), None).await;
        Ok(())
    }

    /// Get the task the slots of its agent and its runtime; when to ask again
    /// if one is not free.
    pub(crate) async fn admit(&self, job: &Assignment, slot: &mut Slot) -> Result<Option<Duration>> {
        let queued = slot.try_acquire().await?;
        let record = self.record(job).await?;
        self.note_slots(job, &record, slot.keys()).await?;
        let Some(place) = queued else {
            if record.wait.is_some_and(|wait| wait.kind == WaitKind::Slot) {
                self.waited(job).await?;
                job.notes.add("▶ slot acquired").await;
            }
            return Ok(None);
        };
        let Queued { stage, key, limit, position, holders } = place;
        let before = record.wait.filter(|wait| wait.kind == WaitKind::Slot);
        let same_queue = before.as_ref().is_some_and(|wait| wait.shown["key"] == json!(key));
        if !same_queue {
            slot.describe(&key).await;
        }
        let line = format!("⏳ queued for {key} (position {position}, limit {limit})");
        if before.is_some() && !same_queue {
            job.notes.add(&line).await;
        }
        let shown = json!({
            "stage": stage, "key": key, "limit": limit, "position": position, "holders": holders,
            "agent_id": job.task.agent.id,
        });
        self.wait(job, WaitKind::Slot, &line, shown).await?;
        Ok(Some(self.slots.timing().look_again(position)))
    }

    /// Record which slots the task holds or queues for, also while it queues:
    /// the end of the run frees them. Those it has no use for any more are
    /// freed now; its pool moved it to another machine, say.
    async fn note_slots(&self, job: &Assignment, record: &AgentTaskRecord, keys: Vec<String>) -> Result<()> {
        if record.slots == keys && record.slot.as_ref() == keys.last() {
            return Ok(());
        }
        for old in record.slot_keys().filter(|old| !keys.contains(old)) {
            self.slots.release(old, &record.id).await?;
        }
        self.update(job, |record| {
            record.slot = keys.last().cloned();
            record.slots.clone_from(&keys);
        })
        .await
    }
}

#[cfg(test)]
#[path = "waiting_tests.rs"]
mod tests;

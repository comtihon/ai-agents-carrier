use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::watch;
use uuid::Uuid;

use crate::event::{Cursor, Event};

/// Older changes are not needed: a client that is further behind loads the
/// stored state.
const KEPT: usize = 2_000;

/// The latest changes of one session, numbered, in memory.
pub struct LiveLog {
    epoch: String,
    changes: Mutex<Changes>,
    /// Tells waiting readers the newest number.
    newest: watch::Sender<u64>,
}

#[derive(Default)]
struct Changes {
    /// The number of the newest one; the first is 1.
    seq: u64,
    kept: VecDeque<Arc<Event>>,
}

impl Default for LiveLog {
    fn default() -> Self {
        Self { epoch: Uuid::new_v4().simple().to_string(), changes: Mutex::default(), newest: watch::Sender::new(0) }
    }
}

impl LiveLog {
    pub(crate) fn publish(&self, event: Event) {
        let mut changes = self.lock();
        if changes.kept.len() == KEPT {
            changes.kept.pop_front();
        }
        changes.kept.push_back(Arc::new(event));
        changes.seq += 1;
        self.newest.send_replace(changes.seq);
    }

    /// Everything published so far is before it.
    pub fn cursor(&self) -> Cursor {
        self.at(self.lock().seq)
    }

    /// The changes after `cursor`, each with the cursor to go on from; waits
    /// until there is one. A single [`Event::Reset`] when they are not known.
    pub async fn after(&self, cursor: &Cursor) -> Vec<(Cursor, Arc<Event>)> {
        let mut newest = self.newest.subscribe();
        loop {
            let found = self.since(cursor);
            // The sender lives as long as `self`, so waiting cannot fail.
            if !found.is_empty() || newest.changed().await.is_err() {
                return found;
            }
        }
    }

    fn since(&self, cursor: &Cursor) -> Vec<(Cursor, Arc<Event>)> {
        let changes = self.lock();
        let dropped = changes.seq - changes.kept.len() as u64;
        if cursor.epoch != self.epoch || !(dropped..=changes.seq).contains(&cursor.seq) {
            return vec![(self.at(changes.seq), Arc::new(Event::Reset))];
        }
        let numbered = (dropped + 1..).zip(&changes.kept);
        numbered.filter(|(seq, _)| *seq > cursor.seq).map(|(seq, event)| (self.at(seq), Arc::clone(event))).collect()
    }

    fn at(&self, seq: u64) -> Cursor {
        Cursor { epoch: self.epoch.clone(), seq }
    }

    fn lock(&self) -> MutexGuard<'_, Changes> {
        self.changes.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests;

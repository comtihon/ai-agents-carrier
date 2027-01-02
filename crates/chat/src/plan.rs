//! The plan of a session: what is to be done, how far it is, and why it changed.

use carrier_core::model::Document;
use carrier_core::{Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

mod ops;
mod runs;

pub use ops::{ItemUpdate, NewItem, PlanOp};

/// Of the history, in bytes. The oldest changes go first.
const MAX_HISTORY: usize = 128 * 1024;

/// Stored under the id of its session. The goal is part of it, so that it and
/// its history change in one write.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub id: String,
    pub goal: String,
    pub rev: u64,
    /// Never deleted, only cancelled.
    pub items: Vec<PlanItem>,
    pub history: Vec<PlanChange>,
    /// How many older changes `history` does not have any more.
    #[serde(default)]
    pub history_dropped: u64,
}

impl Document for Plan {
    const COLLECTION: &'static str = "chat_plans";
    const KIND: &'static str = "chat plan";

    fn id(&self) -> &str {
        &self.id
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    #[default]
    Pending,
    InProgress,
    Done,
    Cancelled,
    /// It was in progress when the agent asked a person. Carrier sets and ends
    /// this, the agent cannot.
    NeedsHuman,
}

impl ItemStatus {
    fn is_active(self) -> bool {
        matches!(self, Self::InProgress | Self::NeedsHuman)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlanItem {
    pub id: String,
    pub parent: Option<String>,
    pub title: String,
    /// What is required.
    pub details: String,
    pub done_when: String,
    pub status: ItemStatus,
    pub result: Option<String>,
    /// Why it was cancelled.
    pub reason: Option<String>,
    /// What the person is asked.
    pub question: Option<String>,
    pub files: Vec<String>,
    pub commits: Vec<String>,
    /// Who does it, when it is a job of a run.
    pub agent: Option<ItemAgent>,
    /// The item is this run, or a job of it. Carrier keeps it as the run is.
    pub run_id: Option<String>,
    /// Which job of the run; `None`: all of it.
    pub job_id: Option<String>,
    /// The end of the transcript when work on it began…
    pub first_pos: Option<u64>,
    /// …and when it ended.
    pub last_pos: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemAgent {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Author {
    Agent,
    Carrier,
    User(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanChange {
    /// The `rev` of the plan it led to.
    pub rev: u64,
    pub at: DateTime<Utc>,
    pub by: Author,
    /// `None`: the goal.
    pub item: Option<String>,
    /// The fields that changed, with their new values.
    pub fields: Object,
}

/// Counts by status, and where the work is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSummary {
    pub total: usize,
    pub pending: usize,
    pub in_progress: usize,
    pub done: usize,
    pub cancelled: usize,
    pub needs_human: usize,
    pub current: Option<CurrentItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentItem {
    pub id: String,
    pub title: String,
    pub status: ItemStatus,
}

/// Who changes the plan, when, and where the transcript is by then.
#[derive(Debug, Clone)]
pub(crate) struct Occasion {
    pub by: Author,
    pub at: DateTime<Utc>,
    pub pos: u64,
}

impl Plan {
    pub fn new(session: &str, goal: String) -> Self {
        Self { id: session.to_owned(), goal, rev: 1, items: Vec::new(), history: Vec::new(), history_dropped: 0 }
    }

    pub fn summary(&self) -> PlanSummary {
        let mut summary = PlanSummary { total: self.items.len(), ..PlanSummary::default() };
        for item in &self.items {
            *match item.status {
                ItemStatus::Pending => &mut summary.pending,
                ItemStatus::InProgress => &mut summary.in_progress,
                ItemStatus::Done => &mut summary.done,
                ItemStatus::Cancelled => &mut summary.cancelled,
                ItemStatus::NeedsHuman => &mut summary.needs_human,
            } += 1;
        }
        let current = self.current();
        summary.current = current.map(|i| CurrentItem { id: i.id.clone(), title: i.title.clone(), status: i.status });
        summary
    }

    /// The item being worked on: the first active one none of whose children
    /// is. Also one of a run, such as a job an agent is at: clients show what
    /// happens, whoever does it.
    pub fn current(&self) -> Option<&PlanItem> {
        self.innermost(|_| true)
    }

    /// [`Self::current`] of what the assistant does itself: it works beside its
    /// runs, not on them, and what those wait for their own questions say.
    pub(crate) fn current_of_assistant(&self) -> Option<&PlanItem> {
        self.innermost(|item| item.run_id.is_none())
    }

    fn innermost(&self, counts: impl Fn(&PlanItem) -> bool) -> Option<&PlanItem> {
        let active = || self.items.iter().filter(|item| item.status.is_active() && counts(item));
        active().find(|item| active().all(|other| other.parent.as_ref() != Some(&item.id)))
    }

    /// What the assistant works on waits for the answer to `question`.
    pub(crate) fn ask(&mut self, question: &str, occasion: &Occasion) {
        let Some(id) = self.current_of_assistant().map(|item| item.id.clone()) else { return };
        let mut next = self.clone();
        for item in next.items.iter_mut().filter(|i| i.id == id && i.status == ItemStatus::InProgress) {
            item.status = ItemStatus::NeedsHuman;
            item.question = Some(question.to_owned());
        }
        self.replace_with(next, occasion);
    }

    /// Nothing is open any more: work goes on.
    pub(crate) fn answered(&mut self, occasion: &Occasion) {
        let mut next = self.clone();
        for item in next.items.iter_mut().filter(|i| i.status == ItemStatus::NeedsHuman && i.run_id.is_none()) {
            item.status = ItemStatus::InProgress;
            item.question = None;
        }
        self.replace_with(next, occasion);
    }

    /// Take over `next` and record how it differs. Without a difference the
    /// plan stays as it is, `rev` included.
    fn replace_with(&mut self, mut next: Self, occasion: &Occasion) {
        let rev = self.rev + 1;
        let change = |item, fields| PlanChange { rev, at: occasion.at, by: occasion.by.clone(), item, fields };
        let mut changes = Vec::new();
        if next.goal != self.goal {
            changes.push(change(None, Object::from_iter([("goal".to_owned(), Value::from(next.goal.clone()))])));
        }
        for item in &mut next.items {
            let old = self.items.iter().find(|old| old.id == item.id);
            item.mark_range(old, occasion.pos);
            let fields = item.differences(&old.cloned().unwrap_or_default());
            if !fields.is_empty() {
                changes.push(change(Some(item.id.clone()), fields));
            }
        }
        if changes.is_empty() {
            return;
        }
        next.rev = rev;
        next.history.extend(changes);
        next.shorten_history();
        *self = next;
    }

    /// The latest change stays, however long.
    fn shorten_history(&mut self) {
        let mut size = 0;
        let is_kept = |change: &&PlanChange| {
            size += size_of(change);
            change.rev == self.rev || size <= MAX_HISTORY
        };
        let dropped = self.history.len() - self.history.iter().rev().take_while(is_kept).count();
        self.history.drain(..dropped);
        self.history_dropped += dropped as u64;
    }

    fn position(&self, id: &str) -> Result<usize> {
        let found = self.items.iter().position(|item| item.id == id);
        found.ok_or_else(|| Error::Invalid(format!("the plan has no item '{id}'")))
    }
}

impl PlanItem {
    /// Note where in the transcript work on it begins and ends.
    fn mark_range(&mut self, old: Option<&Self>, pos: u64) {
        let was_active = old.is_some_and(|old| old.status.is_active());
        if self.status.is_active() {
            self.first_pos = self.first_pos.or(Some(pos));
            self.last_pos = None;
        } else if was_active || (self.status == ItemStatus::Done && self.last_pos.is_none()) {
            self.first_pos = self.first_pos.or(Some(pos));
            self.last_pos = Some(pos);
        }
    }

    fn differences(&self, old: &Self) -> Object {
        let fields = |item: &Self| match serde_json::to_value(item) {
            Ok(Value::Object(fields)) => fields,
            _ => Object::new(),
        };
        let old = fields(old);
        fields(self).into_iter().filter(|(name, value)| name != "id" && old.get(name) != Some(value)).collect()
    }
}

fn size_of(value: &impl Serialize) -> usize {
    serde_json::to_string(value).map_or(0, |json| json.len())
}

#[cfg(test)]
mod tests;

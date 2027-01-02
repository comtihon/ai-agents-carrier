use carrier_core::{Error, Result};
use serde::{Deserialize, Serialize};

use super::{size_of, ItemStatus, Occasion, Plan, PlanItem};

/// Of goal and items, in bytes: with the history they are one document, which
/// the database limits, and every change sends them to the clients.
pub(super) const MAX_SIZE: usize = 1024 * 1024;

/// One operation of the tool `update_plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PlanOp {
    SetGoal { goal: String },
    Add(NewItem),
    Update(ItemUpdate),
    Cancel { id: String, reason: String },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NewItem {
    pub title: String,
    pub parent: Option<String>,
    pub details: String,
    pub done_when: String,
    pub status: ItemStatus,
}

/// Fields that are left out stay as they are.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ItemUpdate {
    pub id: String,
    pub title: Option<String>,
    /// An empty one moves the item to the top level.
    pub parent: Option<String>,
    pub details: Option<String>,
    pub done_when: Option<String>,
    pub status: Option<ItemStatus>,
    pub result: Option<String>,
    pub files: Option<Vec<String>>,
    pub commits: Option<Vec<String>>,
}

impl Plan {
    /// Apply all of `ops`, or none when one is refused.
    pub(crate) fn update(&mut self, ops: &[PlanOp], occasion: &Occasion) -> Result<()> {
        let mut next = self.clone();
        for op in ops {
            match op {
                PlanOp::SetGoal { goal } => next.goal = required("goal", goal)?,
                PlanOp::Add(item) => next.add(item)?,
                PlanOp::Update(update) => next.update_item(update)?,
                PlanOp::Cancel { id, reason } => {
                    let reason = required("reason for cancelling an item", reason)?;
                    let at = next.own_position(id)?;
                    next.items[at].set_status(ItemStatus::Cancelled)?;
                    next.items[at].reason = Some(reason);
                }
            }
        }
        if size_of(&(&next.goal, &next.items)) > MAX_SIZE {
            return Err(Error::Invalid(format!("the plan would be longer than {MAX_SIZE} bytes; shorten its texts")));
        }
        self.replace_with(next, occasion);
        Ok(())
    }

    fn add(&mut self, new: &NewItem) -> Result<()> {
        if let Some(parent) = &new.parent {
            self.position(parent)?;
        }
        self.items.push(PlanItem {
            // Items are never deleted, so their number is a new id.
            id: (self.items.len() + 1).to_string(),
            parent: new.parent.clone(),
            title: required("title of an item", &new.title)?,
            details: new.details.clone(),
            done_when: new.done_when.clone(),
            status: settable(new.status)?,
            ..PlanItem::default()
        });
        Ok(())
    }

    fn update_item(&mut self, update: &ItemUpdate) -> Result<()> {
        let at = self.own_position(&update.id)?;
        if let Some(parent) = &update.parent {
            let parent = Some(parent.clone()).filter(|parent| !parent.is_empty());
            self.check_parent(&update.id, parent.as_deref())?;
            self.items[at].parent = parent;
        }
        let item = &mut self.items[at];
        if let Some(title) = &update.title {
            item.title = required("title of an item", title)?;
        }
        if let Some(status) = update.status {
            item.set_status(settable(status)?)?;
        }
        if let Some(result) = &update.result {
            item.result = Some(result.clone());
        }
        for (field, new) in [(&mut item.details, &update.details), (&mut item.done_when, &update.done_when)] {
            if let Some(new) = new {
                field.clone_from(new);
            }
        }
        for (field, new) in [(&mut item.files, &update.files), (&mut item.commits, &update.commits)] {
            if let Some(new) = new {
                field.clone_from(new);
            }
        }
        Ok(())
    }

    /// Where an item is that may be changed. Those of a run are as the run is.
    fn own_position(&self, id: &str) -> Result<usize> {
        let at = self.position(id)?;
        if self.items[at].run_id.is_some() {
            return Err(Error::Invalid(format!("item '{id}' shows work that agents do; only that work changes it")));
        }
        Ok(at)
    }

    /// Stored items have no cycle, so going up from `parent` ends.
    fn check_parent(&self, id: &str, parent: Option<&str>) -> Result<()> {
        let mut above = parent;
        while let Some(ancestor) = above {
            if ancestor == id {
                return Err(Error::Invalid(format!("item '{id}' cannot be moved below itself")));
            }
            above = self.items[self.position(ancestor)?].parent.as_deref();
        }
        Ok(())
    }
}

impl PlanItem {
    fn set_status(&mut self, status: ItemStatus) -> Result<()> {
        if self.status == ItemStatus::NeedsHuman {
            // While a person is asked, "in progress" is what the item already is.
            if status == ItemStatus::InProgress {
                return Ok(());
            }
            let id = &self.id;
            return Err(Error::Invalid(format!("item '{id}' waits for a person; change its status after the answer")));
        }
        self.status = status;
        self.question = None;
        self.reason = None;
        Ok(())
    }
}

fn settable(status: ItemStatus) -> Result<ItemStatus> {
    match status {
        ItemStatus::Cancelled => Err(Error::Invalid("use the operation cancel, with a reason".into())),
        ItemStatus::NeedsHuman => {
            Err(Error::Invalid("needs_human is set by carrier while a question is open; ask the question".into()))
        }
        status => Ok(status),
    }
}

fn required(what: &str, text: &str) -> Result<String> {
    match text.trim() {
        "" => Err(Error::Invalid(format!("the {what} is missing"))),
        text => Ok(text.to_owned()),
    }
}

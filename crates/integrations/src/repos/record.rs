//! What carrier remembers of the items it exchanges with a repository.

use carrier_core::model::{Document, ResourceKind};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// `kind:id`, how items are named in records and answers.
pub(super) fn key(kind: ResourceKind, id: &str) -> String {
    format!("{}:{id}", kind.label())
}

/// The opposite of [`key`].
pub(super) fn split(key: &str) -> (&str, &str) {
    key.split_once(':').unwrap_or((key, ""))
}

/// Why an item is not in step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TroubleKind {
    /// It must not leave carrier as it is.
    Blocked,
    /// Changed on both sides.
    Conflict,
}

/// What an administrator or the owner has to look at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trouble {
    /// What kind.
    pub kind: TroubleKind,
    /// In words, without the credential itself.
    pub reason: String,
    /// The version of the item this is about.
    #[serde(default)]
    pub digest: Option<String>,
}

/// An item as it was when both sides last agreed. The item belongs to this
/// repository as long as the record exists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ItemRecord {
    /// `kind:id`, so an item has one repository at most.
    #[serde(alias = "_id")]
    pub id: String,
    /// The repository.
    pub repo_id: String,
    /// Its file.
    pub path: String,
    /// Of the item; `None`: it did not exist.
    pub digest: Option<String>,
    /// Git's id of the file; `None`: there was none.
    pub blob: Option<String>,
    /// The commit that brought the file.
    pub commit: Option<String>,
    /// When they agreed.
    pub synced_at: Option<DateTime<Utc>>,
    /// Why they do not agree now.
    pub trouble: Option<Trouble>,
}

impl Document for ItemRecord {
    const COLLECTION: &'static str = "definition_repo_items";
    const KIND: &'static str = "repository item";
    fn id(&self) -> &str {
        &self.id
    }
}

/// Who changed an item since it was exported. Without it the change is
/// exported as well, but in nobody's name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ItemChange {
    /// `kind:id`.
    #[serde(alias = "_id")]
    pub id: String,
    /// The repository that is to hear of it.
    pub repo_id: String,
    /// Display name.
    pub author: String,
    /// Their id.
    pub user_id: String,
    /// When.
    pub at: Option<DateTime<Utc>>,
}

impl Document for ItemChange {
    const COLLECTION: &'static str = "definition_repo_changes";
    const KIND: &'static str = "repository change";
    fn id(&self) -> &str {
        &self.id
    }
}

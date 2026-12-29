//! The list of conversations: what each is about and how it stands. Kept
//! apart from the conversations, which can be large.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::{Caller, Document};
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::drafts::owner_key as owner;

const TITLE_CHARS: usize = 80;
const MAX_RACES: usize = 20;
/// How long a turn counts as going on without a sign of life.
const ALIVE: Duration = Duration::from_secs(60);
pub const SIGN_OF_LIFE: Duration = Duration::from_secs(20);

pub const INTERRUPTED: &str = "The answer was interrupted; send another message to go on.";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    NotStarted,
    Working,
    WaitingForInput,
    Finished,
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Head {
    /// Of the conversation.
    pub id: String,
    owner: String,
    pub title: String,
    pub status: Status,
    #[serde(default)]
    pub error: Option<String>,
    /// While it works: when it counts as interrupted.
    #[serde(default)]
    alive_until: Option<DateTime<Utc>>,
    /// Workflows it made drafts of, the latest last.
    #[serde(default)]
    pub workflows: Vec<String>,
    /// `None`: from before there was a list.
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

impl Document for Head {
    const COLLECTION: &'static str = "chat_thread_heads";
    const KIND: &'static str = "conversation";

    fn id(&self) -> &str {
        &self.id
    }
}

/// The first line of a message, as a title.
pub fn title_of(message: &str) -> String {
    let line = message.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    match line.char_indices().nth(TITLE_CHARS) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line.to_owned(),
    }
}

impl Head {
    pub fn new(id: &str, caller: &Caller, title: String) -> Self {
        let now = Some(Utc::now());
        Self { id: id.into(), owner: owner(caller), title, created_at: now, updated_at: now, ..Self::default() }
    }

    /// For one from before there was a list.
    pub fn of_old(id: &str, owner: &str, title: String, status: Status) -> Self {
        Self { id: id.into(), owner: owner.into(), title, status, ..Self::default() }
    }

    /// As people are shown it.
    pub fn view(&self) -> Value {
        let lost = self.status == Status::Working && self.alive_until.is_none_or(|until| until < Utc::now());
        let status = if lost { Status::Failed } else { self.status };
        let error = if lost { Some(INTERRUPTED) } else { self.error.as_deref() };
        json!({
            "id": self.id,
            "title": self.title,
            "status": status,
            "error": error,
            "workflows": self.workflows,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
}

#[derive(Clone)]
pub struct Heads(pub Arc<dyn Repository<Head>>);

impl Heads {
    /// The caller's, the latest first.
    pub async fn of(&self, caller: &Caller) -> Result<Vec<Head>> {
        let mut heads = self.0.find(Object::from_iter([("owner".to_owned(), json!(owner(caller)))])).await?;
        heads.sort_by_cached_key(|head| (std::cmp::Reverse(head.updated_at), head.id.clone()));
        Ok(heads)
    }

    pub async fn get(&self, caller: &Caller, id: &str) -> Result<Head> {
        let head = self.0.get(id).await?.filter(|head| head.owner == owner(caller));
        head.ok_or_else(|| Error::NotFound(format!("Conversation '{id}' not found")))
    }

    async fn change(&self, id: &str, change: impl Fn(&mut Head) + Send + Sync) -> Result<()> {
        for _ in 0..MAX_RACES {
            let Some(mut found) = self.0.get_versioned(id).await? else { return Ok(()) };
            change(&mut found.item);
            if self.0.replace_version(&found.item, &found.version).await? {
                return Ok(());
            }
        }
        Err(Error::Conflict(format!("conversation '{id}' is being changed by others")))
    }

    /// A turn of it began; `message` names a new one.
    pub async fn begin(&self, caller: &Caller, id: &str, message: Option<&str>) -> Result<()> {
        let title = message.map(title_of).unwrap_or_default();
        match self.0.insert(&Head::new(id, caller, title.clone())).await {
            Ok(()) | Err(Error::Conflict(_)) => {}
            Err(error) => return Err(error),
        }
        self.change(id, |head| {
            if head.title.is_empty() {
                head.title.clone_from(&title);
            }
            head.status = Status::Working;
            head.error = None;
            head.updated_at = Some(Utc::now());
            head.alive_until = Some(Utc::now() + ALIVE);
        })
        .await
    }

    pub async fn still_working(&self, id: &str) -> Result<()> {
        self.change(id, |head| {
            head.status = Status::Working;
            head.alive_until = Some(Utc::now() + ALIVE);
        })
        .await
    }

    pub async fn end(&self, id: &str, status: Status, error: Option<&str>) -> Result<()> {
        self.change(id, |head| {
            head.status = status;
            head.error = error.map(str::to_owned);
            head.updated_at = Some(Utc::now());
            head.alive_until = None;
        })
        .await
    }

    pub async fn rename(&self, caller: &Caller, id: &str, title: &str) -> Result<Head> {
        self.get(caller, id).await?;
        let title = title_of(title);
        if title.is_empty() {
            return Err(Error::Invalid("the title is empty".into()));
        }
        self.change(id, |head| head.title.clone_from(&title)).await?;
        self.get(caller, id).await
    }

    pub async fn made_draft(&self, id: &str, workflow_id: &str) -> Result<()> {
        self.change(id, |head| {
            head.workflows.retain(|known| known != workflow_id);
            head.workflows.push(workflow_id.to_owned());
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_is_the_first_line() {
        assert_eq!(title_of("\n  Fix the report \nplease"), "Fix the report");
        assert_eq!(title_of(&"é".repeat(100)), format!("{}…", "é".repeat(TITLE_CHARS)));
    }

    #[test]
    fn work_without_a_sign_of_life_was_interrupted() {
        let mut head = Head::new("t", &Caller::System, "T".into());
        head.status = Status::Working;
        head.alive_until = Some(Utc::now() + ALIVE);
        assert_eq!(head.view()["status"], "working");
        head.alive_until = Some(Utc::now() - ALIVE);
        assert_eq!(
            (head.view()["status"].clone(), head.view()["error"].clone()),
            (json!("failed"), json!(INTERRUPTED))
        );
    }
}

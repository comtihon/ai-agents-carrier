//! What has to be remembered between steps, runs and passes of the job.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::ports::KeyValueStore;
use carrier_core::{json, Error, Result, Value};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::github::api::Repo;
use crate::github::readiness::Check;

const NAMESPACE: &str = "github_base";
/// Longest time without anybody looking at a note.
pub(super) const KEEP: Duration = Duration::from_secs(30 * 24 * 3600);
const FIX: &str = "fix:";
const WAIT: &str = "wait:";

/// Identifies a check in every commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Name {
    pub app: String,
    pub name: String,
}

impl Name {
    pub fn is_of(&self, check: &Check) -> bool {
        self.app == check.app && self.name == check.name
    }
}

impl From<&Check> for Name {
    fn from(check: &Check) -> Self {
        Self { app: check.app.clone(), name: check.name.clone() }
    }
}

/// The pull request that repairs a base branch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Fix {
    pub repo: String,
    pub base: String,
    pub number: u64,
    pub url: String,
    pub installation: String,
    /// The run that found the problem: its workflow does the repair.
    pub run_id: String,
    /// The rule that started that run; empty when somebody did by hand.
    pub rule: String,
    pub checks: Vec<Name>,
    /// What an agent found out about the problem; data.
    pub diagnosis: String,
    /// The commit without changes it began with; empty when it is not known.
    pub start: String,
    pub opened: DateTime<Utc>,
    /// Runs started for it, and the last one.
    pub attempts: u32,
    pub last_run: Option<String>,
    /// `None` while it is open, as far as anybody noticed.
    pub end: Option<End>,
    /// When an earlier repair of the branch helped: somebody may still wait for
    /// that one.
    pub helped_before: Option<DateTime<Utc>>,
    /// Opened because the branch itself was red, and no pull request waits for it
    /// so far: whether a commit can help is not known.
    #[serde(default)]
    pub from_branch: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum How {
    Merged,
    /// Carrier closed it: the checks passed again.
    NotNeeded,
    /// Somebody closed it.
    Closed,
}

/// What became of a repair, and when that was noticed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(super) struct End {
    pub how: How,
    pub at: DateTime<Utc>,
}

impl End {
    /// `pr` is the pull request of the repair; `None` when it is open.
    pub fn of(pr: &Value) -> Option<Self> {
        let how = if pr["merged"] == true || pr["merged_at"].is_string() {
            How::Merged
        } else if pr["state"] != "open" {
            How::Closed
        } else {
            return None;
        };
        Some(Self { how, at: Utc::now() })
    }
}

impl Fix {
    /// When the base branch was last found to work because of a repair.
    pub fn helped(&self) -> Option<DateTime<Utc>> {
        let end = self.end.filter(|end| end.how != How::Closed).map(|end| end.at);
        end.max(self.helped_before)
    }
}

/// A pull request that cannot go on before its base branch works.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Wait {
    pub repo: String,
    pub number: u64,
    pub base: String,
    pub installation: String,
    pub head: String,
    pub run_id: String,
    pub rule: String,
    pub checks: Vec<Name>,
    pub since: DateTime<Utc>,
    /// The commit of the base branch it was blocked by.
    pub tip: String,
    /// A newer one, and when it was first seen.
    pub moved: Option<(String, DateTime<Utc>)>,
    /// When it was last made sure that the pull request is still open.
    pub kept: DateTime<Utc>,
    /// Carrier asked a person for this reason and no other.
    pub asked: bool,
}

/// When GitHub was asked to run something again.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Asked {
    pub at: DateTime<Utc>,
}

#[derive(Clone)]
pub(in crate::github) struct Notes(Arc<dyn KeyValueStore>);

pub(super) fn fix_key(repo: &str, base: &str) -> String {
    format!("{FIX}{}:{base}", repo.to_lowercase())
}

pub(super) fn wait_key(repo: &str, number: u64) -> String {
    format!("{WAIT}{}:{number}", repo.to_lowercase())
}

/// A key about one thing in `repo`.
pub(super) fn key(what: &str, repo: &Repo, of: &str) -> String {
    format!("{what}:{}:{of}", repo.as_str().to_lowercase())
}

impl Notes {
    pub fn new(store: Arc<dyn KeyValueStore>) -> Self {
        Self(store)
    }

    pub(super) async fn read<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let Some(value) = self.0.get(NAMESPACE, key).await? else { return Ok(None) };
        serde_json::from_value(value).map(Some).map_err(|e| Error::internal(format!("{key} cannot be read: {e}")))
    }

    pub(in crate::github) async fn write(&self, key: &str, note: &impl Serialize) -> Result<()> {
        self.0.set(NAMESPACE, key, json!(note), Some(KEEP)).await
    }

    /// Whether nobody had written `key`.
    pub(super) async fn write_once(&self, key: &str, note: &impl Serialize, keep: Duration) -> Result<bool> {
        self.0.set_once(NAMESPACE, key, json!(note), Some(keep)).await
    }

    pub(super) async fn forget(&self, key: &str) -> Result<()> {
        self.0.delete(NAMESPACE, key).await.map(drop)
    }

    pub(super) async fn save_fix(&self, fix: &Fix) -> Result<()> {
        self.write(&fix_key(&fix.repo, &fix.base), fix).await
    }

    pub(super) async fn save_wait(&self, wait: &Wait) -> Result<()> {
        self.write(&wait_key(&wait.repo, wait.number), wait).await
    }

    /// The keys of all repairs and of all that wait.
    pub(super) async fn open(&self) -> Result<(Vec<String>, Vec<String>)> {
        let keys = self.0.keys(NAMESPACE).await?.into_iter();
        let (fixes, others): (Vec<_>, Vec<_>) = keys.partition(|key| key.starts_with(FIX));
        Ok((fixes, others.into_iter().filter(|key| key.starts_with(WAIT)).collect()))
    }
}

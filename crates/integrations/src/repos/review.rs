//! What waits for an administrator: conflicts and held deletions.

use std::sync::Arc;

use carrier_auth::visibility::require_super_admin;
use carrier_core::model::Caller;
use carrier_core::{Error, Result};
use serde::{Deserialize, Serialize};

use super::admin::RepoView;
use super::apply::edit;
use super::exchange::unknown;
use super::local::Side;
use super::model::DefinitionRepo;
use super::record::{split, ItemRecord, TroubleKind};
use super::service::DefinitionRepos;

/// The side whose version stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Keep {
    /// It replaces the file.
    Carrier,
    /// The file replaces it.
    Git,
}

/// Both versions of an item, as YAML. `None`: deleted there.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConflictView {
    /// `agent`, `workflow` or `script`.
    pub kind: String,
    /// Its id.
    pub id: String,
    /// Its file.
    pub path: String,
    /// Carrier's version.
    pub carrier: Option<String>,
    /// Git's version.
    pub git: Option<String>,
}

/// A digest and a blob nothing has.
const OTHER: &str = "";

impl DefinitionRepos {
    async fn conflict(&self, repo: &DefinitionRepo, key: &str) -> Result<(Side, ItemRecord)> {
        let mut side = self.side(repo).await?;
        let record = side.records.remove(key);
        let conflict = |record: &ItemRecord| record.trouble.as_ref().is_some_and(|t| t.kind == TroubleKind::Conflict);
        let record = record.filter(conflict).ok_or_else(|| unknown(key))?;
        Ok((side, record))
    }

    /// Path and content id of the file now.
    async fn file_now(&self, repo: &DefinitionRepo, record: &ItemRecord) -> Result<(Option<String>, Option<String>)> {
        let session = self.open(repo).await?;
        let Some(head) = session.head(&repo.git_ref).await? else { return Ok((None, None)) };
        let Some(blob) = session.blob_of(&head, &record.path).await? else { return Ok((None, None)) };
        let text = session.text(&blob).await?;
        Ok((Some(blob), Some(text)))
    }

    /// Both versions of an item that was changed on both sides.
    pub async fn conflict_view(&self, caller: &Caller, id: &str, key: &str) -> Result<ConflictView> {
        require_super_admin(caller, "manage definition repositories")?;
        let repo = self.find(id).await?;
        let (side, record) = self.conflict(&repo, key).await?;
        let (_, git) = self.file_now(&repo, &record).await?;
        let carrier = side.items.get(key).map(|item| String::from_utf8_lossy(&item.content).into_owned());
        let (kind, item) = split(key);
        Ok(ConflictView { kind: kind.into(), id: item.into(), path: record.path, carrier, git })
    }

    /// Decide a conflict and sync. Only the versions there are now are decided
    /// about: a later change on the losing side is a new conflict.
    pub async fn resolve(self: &Arc<Self>, caller: &Caller, id: &str, key: &str, keep: Keep) -> Result<RepoView> {
        require_super_admin(caller, "manage definition repositories")?;
        let repo = self.find(id).await?;
        let Some(lock) = self.lock(id).await? else {
            return Err(Error::Conflict("the repository is syncing; try again in a moment".into()));
        };
        let decided = async {
            let (side, record) = self.conflict(&repo, key).await?;
            let decided = match keep {
                Keep::Carrier => {
                    let (blob, _) = self.file_now(&repo, &record).await?;
                    ItemRecord { digest: Some(OTHER.into()), blob, trouble: None, ..record }
                }
                Keep::Git => {
                    let digest = side.items.get(key).map(|item| item.digest.clone());
                    ItemRecord { digest, blob: Some(OTHER.into()), trouble: None, ..record }
                }
            };
            self.records.put(&decided).await
        };
        let decided = decided.await;
        self.unlock(lock).await;
        decided?;
        let by = caller.subject().map_or("system", |subject| subject.id.as_str());
        tracing::info!(repository = id, item = key, ?keep, by, "conflict resolved");
        self.sync_now(caller, id).await
    }

    /// Allow the deletions an administrator was shown, and sync. Others that
    /// came up since still wait.
    pub async fn confirm_deletions(self: &Arc<Self>, caller: &Caller, id: &str, items: &[String]) -> Result<RepoView> {
        require_super_admin(caller, "manage definition repositories")?;
        let held = self.find(id).await?.status.held_deletions;
        let known = |key: &&String| held.in_git.contains(*key) || held.in_carrier.contains(*key);
        let allowed: Vec<String> = items.iter().filter(known).cloned().collect();
        if allowed.is_empty() {
            return Err(Error::Invalid("none of these deletions is waiting; look at the repository again".into()));
        }
        edit(&*self.repos, id, |repo| repo.confirmed_deletions.clone_from(&allowed)).await?;
        let by = caller.subject().map_or("system", |subject| subject.id.as_str());
        tracing::info!(repository = id, items = allowed.len(), by, "deletions confirmed");
        self.sync_now(caller, id).await
    }
}

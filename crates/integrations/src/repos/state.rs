//! Whether each item is safe in a repository, for whoever sees the item; and
//! hearing of changes.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use carrier_auth::access::ChangeObserver;
use carrier_auth::visibility::can_see;
use carrier_core::model::{Caller, Ownership, ResourceKind, Visibility};
use carrier_core::ports::Repository;
use carrier_core::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::document::{digest, RepoItem};
use super::export::one_line;
use super::local::{covers, home};
use super::model::DefinitionRepo;
use super::record::{key, ItemChange, ItemRecord, TroubleKind};
use super::service::DefinitionRepos;

/// Where an item stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupState {
    /// Git has this version.
    BackedUp,
    /// It will, as soon as git takes it.
    Pending,
    /// No repository is to have it.
    CarrierOnly,
    /// Somebody has to change it first.
    Failed,
    /// Changed on both sides; an administrator decides.
    Conflict,
}

/// One item.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ItemBackup {
    /// Where it stands.
    pub state: BackupState,
    /// `private`, `shipped`, `no_repository`, or why it failed.
    pub reason: Option<String>,
    /// The repository.
    pub repo_id: Option<String>,
    /// Its display name.
    pub repo_name: Option<String>,
    /// Its file.
    pub path: Option<String>,
    /// The commit git has it from.
    pub commit: Option<String>,
    /// Since when.
    pub synced_at: Option<DateTime<Utc>>,
}

/// Every item the caller sees, by kind and id.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BackupOverview {
    /// Whether a repository takes items from carrier.
    pub enabled: bool,
    /// By kind, then by id.
    pub items: BTreeMap<&'static str, BTreeMap<String, ItemBackup>>,
}

fn only_here(reason: &str) -> ItemBackup {
    ItemBackup {
        state: BackupState::CarrierOnly,
        reason: Some(reason.into()),
        repo_id: None,
        repo_name: None,
        path: None,
        commit: None,
        synced_at: None,
    }
}

fn state_of<T: RepoItem>(item: &T, repos: &[DefinitionRepo], record: Option<&ItemRecord>) -> Result<ItemBackup> {
    let own = item.ownership();
    let source = item.source();
    let repo = home(repos, source, record, own);
    if let (Some(repo), Some(source)) = (repo.filter(|repo| !repo.mode.exports()), source) {
        return Ok(ItemBackup {
            state: BackupState::BackedUp,
            reason: None,
            repo_id: Some(repo.id.clone()),
            repo_name: Some(repo.title().into()),
            path: Some(source.path.clone()),
            commit: Some(source.commit.clone()),
            synced_at: repo.status.synced_at,
        });
    }
    if own.visibility == Visibility::Private {
        return Ok(only_here("private"));
    }
    if item.shipped() {
        return Ok(only_here("shipped"));
    }
    let Some(repo) = repo.filter(|repo| repo.mode.exports() && covers(repo, own)) else {
        return Ok(only_here("no_repository"));
    };
    let record = record.filter(|record| record.repo_id == repo.id);
    let now = Some(digest(item, repo.mode)?);
    // One synced before the repository took items from carrier has no record
    // until the next sync.
    let agreed = record.map_or(source.is_some(), |record| record.digest == now && record.blob.is_some());
    let trouble = record.and_then(|record| record.trouble.as_ref());
    let (state, reason) = match trouble {
        Some(trouble) if trouble.kind == TroubleKind::Conflict => (BackupState::Conflict, Some(trouble.reason.clone())),
        Some(trouble) if !agreed && trouble.digest == now => (BackupState::Failed, Some(trouble.reason.clone())),
        _ if agreed => (BackupState::BackedUp, None),
        _ => (BackupState::Pending, None),
    };
    Ok(ItemBackup {
        state,
        reason,
        repo_id: Some(repo.id.clone()),
        repo_name: Some(repo.title().into()),
        path: record.map(|r| r.path.clone()).filter(|path| !path.is_empty()),
        commit: record.and_then(|r| r.commit.clone()),
        synced_at: record.and_then(|r| r.synced_at),
    })
}

impl DefinitionRepos {
    /// The state of every item `caller` sees, of one kind or of all.
    pub async fn backup_state(&self, caller: &Caller, kind: Option<&str>) -> Result<BackupOverview> {
        let repos = self.repos.list().await?;
        let records = self.records.list().await?;
        let records: BTreeMap<String, ItemRecord> = records.into_iter().map(|r| (r.id.clone(), r)).collect();
        let enabled = repos.iter().any(|repo| repo.enabled && repo.mode.exports());
        let mut overview = BackupOverview { enabled, items: BTreeMap::new() };
        add(&self.items.agents, caller, kind, &repos, &records, &mut overview).await?;
        add(&self.items.scripts, caller, kind, &repos, &records, &mut overview).await?;
        add(&self.items.workflows, caller, kind, &repos, &records, &mut overview).await?;
        Ok(overview)
    }

    /// Remember who changed an item, if a repository is to hear of it; that
    /// repository.
    pub(super) async fn note(
        &self,
        caller: &Caller,
        kind: ResourceKind,
        id: &str,
        ownership: Option<&Ownership>,
    ) -> Result<Option<String>> {
        if !matches!(kind, ResourceKind::Agent | ResourceKind::Script | ResourceKind::Workflow) {
            return Ok(None);
        }
        let mut repos = self.repos.list().await?;
        repos.retain(|repo| repo.enabled && repo.mode.exports());
        if repos.is_empty() {
            return Ok(None);
        }
        let key = key(kind, id);
        let record = self.records.get(&key).await?;
        let recorded = record.as_ref().and_then(|record| repos.iter().find(|repo| repo.id == record.repo_id));
        let taking = || ownership.and_then(|own| home(&repos, None, None, own));
        let Some(repo) = recorded.or_else(taking) else { return Ok(None) };
        let by = caller.subject();
        let name = by.and_then(|s| s.name.as_deref()).filter(|name| !name.trim().is_empty());
        let change = ItemChange {
            id: key,
            repo_id: repo.id.clone(),
            author: one_line(name.unwrap_or(if by.is_some() { "carrier user" } else { "carrier" })),
            user_id: one_line(
                by.map_or(if matches!(caller, Caller::System) { "system" } else { "api-key" }, |s| &s.id),
            ),
            at: Some(Utc::now()),
        };
        self.changes.put(&change).await?;
        Ok(Some(repo.id.clone()))
    }
}

async fn add<T: RepoItem>(
    stored: &Arc<dyn Repository<T>>,
    caller: &Caller,
    kind: Option<&str>,
    repos: &[DefinitionRepo],
    records: &BTreeMap<String, ItemRecord>,
    overview: &mut BackupOverview,
) -> Result<()> {
    let label = T::RESOURCE.label();
    if kind.is_some_and(|kind| kind != label) {
        return Ok(());
    }
    let mut states = BTreeMap::new();
    for item in stored.list().await?.iter().filter(|item| can_see(caller, item.standing())) {
        let record = records.get(&key(T::RESOURCE, item.id()));
        states.insert(item.id().to_owned(), state_of(item, repos, record)?);
    }
    overview.items.insert(label, states);
    Ok(())
}

/// Tells the repositories what people change, on whatever surface. Weak: they
/// hold the catalog, which holds this.
pub struct RepoObserver(Weak<DefinitionRepos>);

impl RepoObserver {
    /// For [`carrier_auth::access::Catalog::observe`].
    pub fn new(repos: &Arc<DefinitionRepos>) -> Self {
        Self(Arc::downgrade(repos))
    }
}

#[async_trait]
impl ChangeObserver for RepoObserver {
    async fn changed(&self, caller: &Caller, kind: ResourceKind, id: &str, ownership: Option<&Ownership>) {
        let Some(repos) = self.0.upgrade() else { return };
        match repos.note(caller, kind, id, ownership).await {
            Ok(Some(repo)) => repos.export_soon(repo),
            Ok(None) => {}
            // The next sync finds the change by itself, only not who made it.
            Err(error) => tracing::warn!(item = id, %error, "a change was not noted for its repository"),
        }
    }
}

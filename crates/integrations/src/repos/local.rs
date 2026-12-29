//! Carrier's side of a repository that takes items from it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use carrier_core::model::{ItemSource, Ownership, Visibility};
use carrier_core::ports::Repository;
use carrier_core::Result;

use super::apply::Items;
use super::document::{digest, exported, write, RepoItem};
use super::git::Limits;
use super::leak;
use super::model::DefinitionRepo;
use super::parser::is_name;
use super::record::{key, ItemRecord};

/// Whether `repo` takes an item with this visibility.
pub(super) fn covers(repo: &DefinitionRepo, ownership: &Ownership) -> bool {
    match (ownership.visibility, repo.visibility) {
        (Visibility::Private, _) | (_, Visibility::Private) => false,
        (_, Visibility::Public) => true,
        (Visibility::Team, Visibility::Team) => ownership.team_id == repo.team_id,
        (Visibility::Public, Visibility::Team) => false,
    }
}

/// The one repository an item belongs to: where it came from or was exported
/// to, else the most specific one that takes it, the oldest first.
pub(super) fn home<'a>(
    repos: &'a [DefinitionRepo],
    source: Option<&ItemSource>,
    record: Option<&ItemRecord>,
    ownership: &Ownership,
) -> Option<&'a DefinitionRepo> {
    let named = |id: &str| repos.iter().find(|repo| repo.id == id);
    if let Some(repo) = source.and_then(|source| named(&source.repo_id)) {
        return Some(repo);
    }
    if let Some(repo) = record.and_then(|record| named(&record.repo_id)) {
        // Also when it is not to have the item any more: it lets go first.
        if repo.mode.exports() {
            return Some(repo);
        }
    }
    let taking = repos.iter().filter(|repo| repo.mode.exports() && repo.enabled && covers(repo, ownership));
    taking.min_by_key(|repo| (repo.visibility != Visibility::Team, repo.created_at, repo.id.clone()))
}

/// An item as the repository should have it.
#[derive(Debug, Clone)]
pub(super) struct Local {
    pub path: String,
    pub digest: String,
    pub content: Vec<u8>,
    /// Why it must not leave carrier.
    pub blocked: Option<String>,
}

/// Every item that has to do with one repository, by [`key`].
#[derive(Debug, Default)]
pub(super) struct Side {
    pub items: BTreeMap<String, Local>,
    /// They exist, but the repository is not to have them (any more): private,
    /// shipped, another team's.
    pub withdrawn: BTreeMap<String, String>,
    /// What both sides agreed on last.
    pub records: BTreeMap<String, ItemRecord>,
    /// Those of [`Self::records`] that are not stored yet.
    pub unrecorded: BTreeSet<String>,
    /// Items that say they come from this repository.
    pub sourced: BTreeSet<String>,
}

/// `<path>/<folder>/<id>.yaml`.
pub(super) fn path_for<T: RepoItem>(repo: &DefinitionRepo, id: &str) -> String {
    let root = repo.path.trim_matches('/');
    let slash = if root.is_empty() { "" } else { "/" };
    format!("{root}{slash}{}/{id}.yaml", T::FOLDER)
}

/// Why an item cannot be exported.
fn blocked<T: RepoItem>(item: &T, content: &[u8], leak: Option<String>) -> Option<String> {
    if !is_name(item.id(), 128) {
        return Some("its id cannot be a file name: letters, digits, '.', '_' and '-' only".into());
    }
    let limit = Limits::EXPORT.file_bytes;
    if content.len() > limit {
        return Some(format!("larger than {} KiB", limit >> 10));
    }
    let at = leak?;
    Some(format!("looks like it holds a credential: {at}. Use a configured secret by name instead"))
}

pub(super) fn local<T: RepoItem>(item: &T, repo: &DefinitionRepo, path: String) -> Result<Local> {
    let document = exported(item, repo.mode)?;
    let content = write(&document, &path)?;
    let blocked = blocked(item, &content, leak::find(&document));
    Ok(Local { digest: digest(item, repo.mode)?, blocked, content, path })
}

impl Side {
    /// What carrier has for `repo`. `repos` and `records`: all there are.
    pub async fn read(
        repo: &DefinitionRepo,
        repos: &[DefinitionRepo],
        records: Vec<ItemRecord>,
        items: &Items,
    ) -> Result<Self> {
        let all: BTreeMap<String, ItemRecord> = records.into_iter().map(|record| (record.id.clone(), record)).collect();
        let mut side = Self::default();
        side.add(repo, repos, &all, &items.agents).await?;
        side.add(repo, repos, &all, &items.scripts).await?;
        side.add(repo, repos, &all, &items.workflows).await?;
        for (key, record) in all {
            if record.repo_id == repo.id {
                side.records.entry(key).or_insert(record);
            }
        }
        Ok(side)
    }

    async fn add<T: RepoItem>(
        &mut self,
        repo: &DefinitionRepo,
        repos: &[DefinitionRepo],
        records: &BTreeMap<String, ItemRecord>,
        stored: &Arc<dyn Repository<T>>,
    ) -> Result<()> {
        for item in stored.list().await? {
            let key = key(T::RESOURCE, item.id());
            let record = records.get(&key);
            let from_here = item.source().filter(|source| source.repo_id == repo.id);
            if let (Some(source), None) = (from_here, record) {
                // Synced before the repository took items from carrier: both
                // sides had the same then.
                let record = ItemRecord {
                    id: key.clone(),
                    repo_id: repo.id.clone(),
                    path: source.path.clone(),
                    digest: Some(digest(&item, repo.mode)?),
                    blob: Some(source.blob.clone()),
                    commit: Some(source.commit.clone()),
                    ..ItemRecord::default()
                };
                self.records.insert(key.clone(), record);
                self.unrecorded.insert(key.clone());
            }
            if from_here.is_some() {
                self.sourced.insert(key.clone());
            }
            let ours = home(repos, item.source(), record, item.ownership()).is_some_and(|home| home.id == repo.id);
            if ours && !item.shipped() && covers(repo, item.ownership()) {
                let known = record.filter(|r| r.repo_id == repo.id).map(|r| r.path.clone());
                let path = known.or_else(|| from_here.map(|s| s.path.clone())).filter(|path| !path.is_empty());
                let path = path.unwrap_or_else(|| path_for::<T>(repo, item.id()));
                self.items.insert(key, local(&item, repo, path)?);
            } else {
                self.withdrawn.insert(key, path_for::<T>(repo, item.id()));
            }
        }
        Ok(())
    }

    /// Whether git has to hear of the item.
    pub fn is_pending(&self, key: &str) -> bool {
        let agreed = self.records.get(key).and_then(|record| record.digest.as_ref());
        self.items.get(key).map(|item| &item.digest) != agreed
    }

    /// How many do.
    pub fn pending(&self) -> u32 {
        let open = self.items.iter().filter(|(_, item)| item.blocked.is_none()).map(|(key, _)| key);
        let keys = open.chain(self.records.keys().filter(|key| !self.items.contains_key(*key)));
        u32::try_from(keys.filter(|key| self.is_pending(key)).count()).unwrap_or(u32::MAX)
    }
}

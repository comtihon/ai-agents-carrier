//! Changes in carrier to items that came from a repository.

use carrier_auth::visibility::{can_edit, can_manage, team_of};
use carrier_core::model::{Caller, ItemSource, Visibility};
use carrier_core::{Error, Result};

use super::document::{canonical, render, RepoItem, Sourced};
use super::export::one_line;
use super::git::Signature;
use super::model::{DefinitionRepo, RepoMode};
use super::service::DefinitionRepos;

/// Refuse to change a pool or runner that a repository manages: these are
/// changed in git only.
pub fn refuse_managed<T: Sourced>(item: &T) -> Result<()> {
    let Some(source) = item.source() else { return Ok(()) };
    let (label, id) = (T::RESOURCE.label(), item.id());
    Err(Error::Forbidden(format!("{label} '{id}' is managed by repository '{}': change it in git", source.repo_name)))
}

impl DefinitionRepos {
    /// Call before storing `new` over `existing`, once everything else that
    /// can refuse the change has been checked: what was pushed cannot be taken
    /// back. True when the repository has the change now; it then has to be
    /// stored with `Scoped::store_written_back`.
    ///
    /// What the repository does not define (on or off, a limit, the layout) may
    /// be changed freely. Anything else is refused for a read-only repository,
    /// and pushed first for a read-write one. `new` gets its source and
    /// ownership here. `visibility` is the one the request asks for.
    pub async fn before_save<T: RepoItem>(
        &self,
        caller: &Caller,
        existing: &T,
        new: &mut T,
        visibility: Option<Visibility>,
    ) -> Result<bool> {
        let repo = match existing.source() {
            Some(source) => self.repos.get(&source.repo_id).await?,
            None => None,
        };
        let (Some(repo), Some(source)) = (repo, existing.source()) else {
            // An ordinary item, or one whose repository is gone.
            new.set_source(None);
            return Ok(false);
        };
        if repo.mode.exports() {
            // Stored first; git hears of it afterwards.
            new.set_source((repo.mode == RepoMode::Both).then(|| source.clone()));
            return Ok(false);
        }
        let stored = existing.ownership();
        let moved = team_of(new.ownership()) != team_of(stored);
        if moved || visibility.is_some_and(|asked| asked != stored.visibility) {
            return Err(Error::Forbidden(format!(
                "{} '{}' gets its visibility from repository '{}'",
                T::RESOURCE.label(),
                existing.id(),
                repo.title()
            )));
        }
        let grants = std::mem::take(&mut new.ownership_mut().grants);
        *new.ownership_mut() = stored.clone();
        new.ownership_mut().grants = grants;
        if canonical(existing)? == canonical(new)? {
            new.set_source(Some(source.clone()));
            return Ok(false);
        }
        let source = self.write_back(&repo, caller, existing, source, Some(new)).await?;
        new.set_source(Some(source));
        Ok(true)
    }

    /// Call before deleting an item: the same for its file.
    pub async fn before_delete<T: RepoItem>(&self, caller: &Caller, existing: &T) -> Result<()> {
        let Some(source) = existing.source() else { return Ok(()) };
        match self.repos.get(&source.repo_id).await? {
            Some(repo) if repo.mode.exports() => Ok(()),
            Some(repo) => self.write_back(&repo, caller, existing, source, None).await.map(drop),
            None => Ok(()),
        }
    }

    /// Commit and push; the item's new source.
    async fn write_back<T: RepoItem>(
        &self,
        repo: &DefinitionRepo,
        caller: &Caller,
        existing: &T,
        source: &ItemSource,
        new: Option<&T>,
    ) -> Result<ItemSource> {
        let (kind, id, title) = (T::RESOURCE.label(), existing.id(), repo.title());
        if repo.mode != RepoMode::ReadWrite {
            return Err(Error::Forbidden(format!(
                "{kind} '{id}' is managed by repository '{title}' (read-only): duplicate it to customise it"
            )));
        }
        // A push cannot be taken back when the save after it is refused.
        let allowed = match new {
            Some(_) => can_edit(caller, existing.standing()),
            None => can_manage(caller, existing.ownership()),
        };
        if !allowed {
            let verb = if new.is_some() { "change" } else { "delete" };
            return Err(Error::Forbidden(format!("Only the owner of {kind} '{id}' (or a super admin) may {verb} it")));
        }
        let content = new.map(|item| render(item, &source.path)).transpose()?;
        let subject = caller.subject();
        let name = subject.map_or("carrier", |s| s.name.as_deref().filter(|n| !n.is_empty()).unwrap_or("carrier user"));
        let (name, user) = (one_line(name), one_line(subject.map_or("unknown", |s| &s.id)));
        let action = if new.is_some() { "update" } else { "delete" };
        let message =
            format!("carrier: {action} {kind} {id}\n\nChanged in carrier by {name}.\n\nCarrier-User: {user}\n");
        let Some(lock) = self.lock(&repo.id).await? else {
            return Err(Error::Conflict(format!("repository '{title}' is syncing; try again in a moment")));
        };
        let pushed = self.push(repo, source, content.as_deref(), &message, &name).await;
        self.unlock(lock).await;
        let (commit, blob) = pushed?;
        tracing::info!(repository = repo.id, kind, id, commit, "change written back");
        Ok(repo.source(&source.path, &commit, &blob))
    }

    /// The new commit, and the file's id in it.
    async fn push(
        &self,
        repo: &DefinitionRepo,
        source: &ItemSource,
        content: Option<&[u8]>,
        message: &str,
        author: &str,
    ) -> Result<(String, String)> {
        let title = repo.title();
        let failed = |error: Error| match error {
            Error::Upstream(why) => Error::Upstream(format!("repository '{title}': {why}")),
            other => other,
        };
        let session = self.open(repo).await.map_err(failed)?;
        let head = session.fetch(&repo.git_ref).await.map_err(failed)?;
        let path = &source.path;
        if session.blob_of(&head, path).await.map_err(failed)?.as_ref() != Some(&source.blob) {
            return Err(Error::Conflict(format!(
                "{path} changed in git since the last sync: sync repository '{title}' and edit again"
            )));
        }
        let author = Signature { name: author, email: &self.config.commit_email };
        let commit = session.commit(&head, path, content, message, author).await.map_err(failed)?;
        // Nothing may fail once it is pushed.
        let blob = session.blob_of(&commit, path).await.map_err(failed)?;
        session.push(&commit, &repo.git_ref).await.map_err(|error| match error {
            Error::Upstream(why) => Error::Upstream(format!("repository '{title}' refused the change: {why}")),
            other => other,
        })?;
        Ok((commit, blob.unwrap_or_default()))
    }
}

//! Merges in a fork: whose version of files Actions run counts is settled
//! before the merge, and looked at again before a branch gets it.

use super::change::RunFiles;
use super::git::{Entry, Tree};
use super::tree::{self, Commits, Merge, Merged, Resolution, Resolutions};
use super::Sides;
use crate::github::api::{Installation, Repo};
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

pub(super) struct Settled {
    pub sides: Sides,
    run: RunFiles,
    /// Files that become what one side has, whatever the other did.
    pub decided: Resolutions,
}

impl Settled {
    /// `None` when GitHub does not list all files.
    pub async fn of(client: &Installation, repo: &Repo, commits: &Commits) -> ApiResult<Option<Self>> {
        let Some(sides) = Sides::of(client, repo, commits).await? else { return Ok(None) };
        let run = RunFiles::of([&sides.last, &sides.ours, &sides.theirs]);
        Ok(Some(Self { sides, run, decided: Resolutions::new() }))
    }

    /// The files of all three commits that Actions run.
    pub fn run_files(&self) -> impl Iterator<Item = &String> {
        self.sides.paths().into_iter().filter(|path| self.run.has(path))
    }

    /// Decide for `side` about every file Actions run whose versions
    /// (`last`, `ours`, `theirs`) `is_meant` picks.
    pub fn decide(&mut self, side: Resolution, is_meant: impl Fn([Option<&Entry>; 3]) -> bool) {
        let meant = self.run_files().filter(|path| is_meant(self.sides.versions(path)));
        self.decided = meant.map(|path| (path.clone(), side.clone())).collect();
    }

    /// Refuse a tree with another version of a file Actions run.
    pub fn check(&self, merged: &Tree) -> Result<(), String> {
        self.sides.check(merged, |path| self.run.has(path), &self.decided)
    }

    /// A merge of the fork's branch into its update. Where both changed a file
    /// Actions run, the fork's version counts, which it has already.
    pub async fn into_update(client: &Installation, repo: &Repo, commits: &Commits) -> ApiResult<Option<Self>> {
        let mut merge = Self::of(client, repo, commits).await?;
        if let Some(merge) = &mut merge {
            merge.decide(Resolution::Theirs, |[last, ours, theirs]| ours != last && theirs != last && ours != theirs);
        }
        Ok(merge)
    }

    /// Merge. `tested` is the commit GitHub made to see whether it can, if it
    /// can: that one follows files that were moved.
    pub async fn merge(
        &self,
        client: &Installation,
        repo: &Repo,
        commits: &Commits,
        tested: Option<&str>,
    ) -> ApiResult<Merge> {
        if let Some(tested) = tested {
            let parents = &client.commit(repo, tested).await?["parents"];
            let is_parent = |sha: &String| items(parents).iter().any(|parent| text(&parent["sha"]) == *sha);
            if is_parent(&commits.ours) && is_parent(&commits.theirs) {
                if let Some((tree, _)) = client.tree(repo, tested).await?.filter(|(_, files)| self.check(files).is_ok())
                {
                    return Ok(Merge::Clean(Merged::unchanged(tree)));
                }
            }
        }
        tree::merge(client, repo, commits, &self.decided).await
    }
}

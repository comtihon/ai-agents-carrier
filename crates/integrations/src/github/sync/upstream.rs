//! What a branch of a fork gets from upstream, and how it gets there.
//!
//! Where the fork changed or deleted a workflow file, it stays as the fork has
//! it: that is a decision somebody made, and the fork's branch has it already.

use carrier_core::{json, Error, Value};

use super::change::{is_workflow, Incoming};
use super::git::{Entry, Tree, FILE};
use super::tree::{self, Commits, Merge, Resolution, Resolutions};
use super::{explain, Sides, Writers};
use crate::github::api::{Installation, Repo};
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

/// A workflow file that stays as the fork has it.
struct Kept {
    path: String,
    /// `None`: the fork deleted it.
    entry: Option<Entry>,
    /// Whether upstream changed it as well.
    is_disputed: bool,
}

/// Workflow files both sides changed since their last common commit: an update
/// of the fork leaves them as they are.
pub(in crate::github) async fn disputed(
    client: &Installation,
    repo: &Repo,
    commits: &Commits,
) -> ApiResult<Vec<String>> {
    let Some(Sides { last, ours, theirs }) = Sides::of(client, repo, commits).await? else { return Ok(Vec::new()) };
    Ok(kept(&last, &ours, &theirs).into_iter().filter(|file| file.is_disputed).map(|file| file.path).collect())
}

/// What `theirs` of `commits`, a commit of upstream, would change in `ours`.
pub(in crate::github) struct News {
    commits: Commits,
    kept: Vec<Kept>,
    /// What Actions would run once it is pushed.
    pub incoming: Option<Incoming>,
}

impl News {
    pub async fn read(client: &Installation, repo: &Repo, commits: &Commits) -> ApiResult<Self> {
        let commits = commits.clone();
        let Some(Sides { last, ours, theirs }) = Sides::of(client, repo, &commits).await? else {
            let incoming = Some(Incoming::unknown(repo, &commits.theirs));
            return Ok(Self { commits, kept: Vec::new(), incoming });
        };
        let kept = kept(&last, &ours, &theirs);
        let is_kept = |path: &str| kept.iter().any(|file| file.path == path);
        let incoming = Incoming::read(client, repo, [&last, &ours, &theirs], is_kept).await?;
        Ok(Self { commits, kept, incoming })
    }

    /// Create `branch` with everything upstream has.
    pub async fn create(
        &self,
        (client, writers): (&Installation, &Writers<'_>),
        repo: &Repo,
        branch: &str,
    ) -> ApiResult<()> {
        let Commits { ours, theirs, .. } = &self.commits;
        // The branch gets every file of upstream, whoever changed it last.
        let whole = Commits { base: ours.clone(), ours: ours.clone(), theirs: theirs.clone() };
        let write = |writer: Installation| async move {
            let head = self.head(&writer, repo).await?;
            writer.create_branch(repo, branch, &head).await.map(drop)
        };
        match writers.write(client, repo, &whole, write).await {
            // An earlier pass came as far as this.
            Err(error) if error.is(422) => match client.branch_sha(repo, branch).await {
                Ok(head) if self.is_head(client, repo, &head).await? => Ok(()),
                Ok(_) => {
                    let why = format!("the branch {branch} has other commits than carrier would put there; delete it");
                    Err(Error::Conflict(why).into())
                }
                Err(_) => Err(error),
            },
            other => other,
        }
    }

    /// Upstream's commit, or one on top of it with the files that are kept.
    async fn head(&self, writer: &Installation, repo: &Repo) -> ApiResult<String> {
        let theirs = &self.commits.theirs;
        if self.kept.is_empty() {
            return Ok(theirs.clone());
        }
        let change = |file: &Kept| match &file.entry {
            Some(entry) => json!({"path": file.path, "mode": entry.mode, "type": entry.kind, "sha": entry.sha}),
            None => json!({"path": file.path, "mode": FILE, "type": "blob", "sha": null}),
        };
        let changes: Vec<Value> = self.kept.iter().map(change).collect();
        let base = writer.tree_id(repo, theirs).await?;
        let tree = writer.create_tree(repo, &base, changes).await?;
        writer.create_commit(repo, "ci: keep the workflow files of the fork", &tree, &[theirs]).await
    }

    /// Whether `commit` is what [`Self::head`] makes.
    async fn is_head(&self, client: &Installation, repo: &Repo, commit: &str) -> ApiResult<bool> {
        let theirs = &self.commits.theirs;
        if self.kept.is_empty() || commit == theirs {
            return Ok(self.kept.is_empty() && commit == theirs);
        }
        let parents = &client.commit(repo, commit).await?["parents"];
        if !matches!(items(parents), [parent] if text(&parent["sha"]) == *theirs) {
            return Ok(false);
        }
        let (Some((_, now)), Some((_, mut wanted))) =
            tokio::try_join!(client.tree(repo, commit), client.tree(repo, theirs))?
        else {
            return Ok(false);
        };
        for Kept { path, entry, .. } in &self.kept {
            match entry {
                Some(entry) => drop(wanted.insert(path.clone(), entry.clone())),
                None => drop(wanted.remove(path)),
            }
        }
        Ok(now == wanted)
    }

    /// Bring `branch`, which is at `ours`, what upstream has. The inner error
    /// says what is in conflict; nothing was written then.
    pub async fn bring(
        &self,
        (client, writers): (&Installation, &Writers<'_>),
        repo: &Repo,
        branch: &str,
        message: &str,
    ) -> ApiResult<Result<(), String>> {
        let commits = &self.commits;
        let disputed = self.kept.iter().filter(|file| file.is_disputed);
        let fork_side: Resolutions = disputed.map(|file| (file.path.clone(), Resolution::Ours)).collect();
        let merged = if fork_side.is_empty() {
            None
        } else {
            // GitHub would mix both versions, or find a conflict.
            match tree::merge(client, repo, commits, &fork_side).await? {
                Merge::Clean(merged) => Some(merged),
                Merge::Conflicts(found) => return Ok(Err(explain(&found))),
            }
        };
        let merged = &merged;
        let write = |writer: Installation| async move {
            if let Some(merged) = merged {
                let commit = tree::commit(&writer, repo, commits, merged, message).await?;
                writer.move_branch(repo, branch, &commit).await
            } else if commits.base == commits.ours {
                writer.move_branch(repo, branch, &commits.theirs).await
            } else {
                writer.merge_into(repo, branch, &commits.theirs, message).await
            }
        };
        match writers.write(client, repo, commits, write).await {
            Err(error) if error.is(409) => Ok(Err(error.to_string())),
            other => other.map(Ok),
        }
    }
}

/// Workflow files `ours` changed or deleted and `theirs` has otherwise. One
/// that only `ours` ever had is not upstream's business.
fn kept(last: &Tree, ours: &Tree, theirs: &Tree) -> Vec<Kept> {
    let gone = last.keys().filter(|path| !theirs.contains_key(*path));
    let paths = gone.chain(theirs.keys()).filter(|path| is_workflow(path));
    let differs = |path: &&String| ours.get(*path) != last.get(*path) && ours.get(*path) != theirs.get(*path);
    let keep = |path: &String| Kept {
        path: path.clone(),
        entry: ours.get(path).cloned(),
        is_disputed: theirs.get(path) != last.get(path),
    };
    paths.filter(differs).map(keep).collect()
}

/// [`tree::merge`] of the base branch into an update of its fork. In workflow
/// files the fork's side counts, which the base branch has: it runs there
/// already, and nobody has to look at it.
pub(super) async fn merge_into_update(client: &Installation, repo: &Repo, commits: &Commits) -> ApiResult<Merge> {
    let merge = tree::merge(client, repo, commits, &Resolutions::new()).await?;
    let Merge::Conflicts(found) = &merge else { return Ok(merge) };
    let workflows = found.iter().filter(|conflict| is_workflow(&conflict.path));
    let fork_side: Resolutions = workflows.map(|c| (c.path.clone(), Resolution::Theirs)).collect();
    if fork_side.is_empty() {
        return Ok(merge);
    }
    tree::merge(client, repo, commits, &fork_side).await
}

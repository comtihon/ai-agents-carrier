//! Files in `.github/workflows` that a merge brings along. Only an App with a
//! permission of its own may push those, and no agent has it.

use carrier_core::{json, Value};

use super::change::is_workflow;
use super::git::{Tree, FILE};
use super::tree::{self, Commits, Conflict, Merge, Resolution, Resolutions};
use super::{Branches, Writers};
use crate::github::api::{Installation, Repo};
use crate::github::apps::Needs;
use crate::shared::http::ApiResult;

/// Workflow files that `theirs` changed since `last` and `ours` does not have
/// like that.
fn brought<'a>(last: &'a Tree, ours: &Tree, theirs: &'a Tree) -> Vec<&'a String> {
    let paths = last.keys().filter(|path| !theirs.contains_key(*path)).chain(theirs.keys());
    let changed = |path: &&String| theirs.get(*path) != last.get(*path) && theirs.get(*path) != ours.get(*path);
    paths.filter(|path| is_workflow(path)).filter(changed).collect()
}

pub(super) async fn trees(
    client: &Installation,
    repo: &Repo,
    commits: &Commits,
) -> ApiResult<Option<[(String, Tree); 3]>> {
    let trees = tokio::try_join!(
        client.tree(repo, &commits.base),
        client.tree(repo, &commits.ours),
        client.tree(repo, &commits.theirs)
    )?;
    Ok(match trees {
        (Some(last), Some(ours), Some(theirs)) => Some([last, ours, theirs]),
        _ => None,
    })
}

/// Whether merging `theirs` changes workflow files of `ours`. `None` when
/// GitHub does not list all files.
pub(super) async fn brings_workflows(client: &Installation, repo: &Repo, commits: &Commits) -> ApiResult<Option<bool>> {
    let trees = trees(client, repo, commits).await?;
    Ok(trees.map(|[(_, last), (_, ours), (_, theirs)]| !brought(&last, &ours, &theirs).is_empty()))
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

/// Commit the workflow files of the base branch before somebody resolves
/// `conflicts` in other files: whoever does may not push workflow files, and
/// the merge would bring them. Only files the branch itself did not change, with
/// the content they have on the base branch. `false`: there is nothing to do, or
/// the fallback App cannot do it.
pub(super) async fn bring_ahead(
    (client, writers): (&Installation, &Writers<'_>),
    repo: &Repo,
    branches: &Branches,
    commits: &Commits,
    conflicts: &[Conflict],
) -> ApiResult<bool> {
    if writers.fallback.is_none() || conflicts.iter().any(|c| c.path.is_empty() || is_workflow(&c.path)) {
        return Ok(false);
    }
    let Some([(_, last), (tree, ours), (_, theirs)]) = trees(client, repo, commits).await? else { return Ok(false) };
    let entry = |path: &String| match theirs.get(path) {
        Some(entry) => json!({"path": path, "mode": entry.mode, "type": entry.kind, "sha": entry.sha}),
        None => json!({"path": path, "mode": FILE, "type": "blob", "sha": null}),
    };
    let changes: Vec<Value> = brought(&last, &ours, &theirs).into_iter().map(entry).collect();
    if changes.is_empty() {
        return Ok(false);
    }
    let write = async {
        let writer = writers.named(writers.fallback, client, repo, &Needs::WORKFLOWS).await?;
        let message = format!("ci: take the workflow files of {}", branches.base);
        let tree = writer.create_tree(repo, &tree, changes).await?;
        let commit = writer.create_commit(repo, &message, &tree, &[&commits.ours]).await?;
        writer.move_branch(repo, &branches.head, &commit).await
    };
    match write.await {
        Ok(()) => Ok(true),
        // The conflict is reported as it is; whoever solves it learns about these files.
        Err(error) if error.status.is_some_and(|status| (400..500).contains(&status) && status != 429) => {
            tracing::info!(repo = repo.as_str(), %error, "GitHub: workflow files of the base branch were not brought");
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

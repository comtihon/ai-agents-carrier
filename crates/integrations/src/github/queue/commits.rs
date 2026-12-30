//! Who made a commit, and what it changes.

use carrier_core::Value;

use super::DEPENDABOT;
use crate::github::api::{encoded, Installation, Repo};
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

/// Brings branches up to date where the repository merges with a workflow.
const WORKFLOWS: &str = "github-actions[bot]";
/// What GitHub signs with.
const GITHUB: &str = "web-flow";
/// GitHub lists no more files of a commit or comparison.
const MAX_FILES: usize = 300;

/// Whether GitHub made the commit for `login`. Anybody can write another author
/// into a commit of their own, and sign it, but only GitHub signs as [`GITHUB`].
pub(super) fn made_by(commit: &Value, login: &str) -> bool {
    commit["author"]["login"] == login
        && commit["committer"]["login"] == GITHUB
        && commit["commit"]["verification"]["verified"] == true
}

/// How many of `all`, the commits of a pull request, come before the merges of
/// the base branch at its end.
pub(super) async fn own_commits(
    client: &Installation,
    repo: &Repo,
    base: &str,
    all: &[Value],
    bot: &str,
) -> ApiResult<usize> {
    let mut own = all.len();
    while own > 1 && only_updates(client, repo, base, (&all[own - 2], &all[own - 1]), bot).await? {
        own -= 1;
    }
    Ok(own)
}

/// Whether `last` merges the base branch into `before`, and nothing else. Its
/// author proves neither: carrier's App also merges other branches for agents,
/// and writes merge commits with files an agent resolved.
async fn only_updates(
    client: &Installation,
    repo: &Repo,
    base: &str,
    (before, last): (&Value, &Value),
    bot: &str,
) -> ApiResult<bool> {
    let parents: Vec<String> = items(&last["parents"]).iter().map(|parent| text(&parent["sha"])).collect();
    let [first, merged] = parents.as_slice() else { return Ok(false) };
    let is_ours = made_by(last, WORKFLOWS) || made_by(last, bot);
    if !is_ours || before["sha"] != **first || merged.is_empty() {
        return Ok(false);
    }
    if client.compare(repo, merged, base).await?.merge_base != *merged {
        return Ok(false);
    }
    let old = changes_since(client, repo, merged, first).await?;
    Ok(old.is_some() && old == changes_since(client, repo, merged, &text(&last["sha"])).await?)
}

/// Whether Dependabot only moved its commit to a newer base: both are its own
/// and change the same lines.
pub(super) async fn same_change(client: &Installation, repo: &Repo, old: &str, new: &str) -> ApiResult<bool> {
    let (old, new) = (client.commit(repo, old).await?, client.commit(repo, new).await?);
    let lines = |commit: &Value| {
        let is_own = made_by(commit, DEPENDABOT) && items(&commit["parents"]).len() == 1;
        is_own.then(|| changes(&commit["files"], false)).flatten()
    };
    let before = lines(&old);
    Ok(before.is_some() && before == lines(&new))
}

/// A file, what happened to it, and its changed lines.
type Change = (String, String, String, String);

/// What `head` changes since it left `base`.
async fn changes_since(client: &Installation, repo: &Repo, base: &str, head: &str) -> ApiResult<Option<Vec<Change>>> {
    let range = format!("{}...{}", encoded(base), encoded(head));
    let path = format!("/repos/{}/compare/{range}", repo.as_str());
    Ok(changes(&client.get(&path, "comparing the commits").await?["files"], true))
}

/// `None` when GitHub does not show all. It leaves out the lines of a big or
/// binary file; with `or_content`, the id of its whole content stands for them.
fn changes(files: &Value, or_content: bool) -> Option<Vec<Change>> {
    let files = items(files);
    if files.is_empty() || files.len() >= MAX_FILES {
        return None;
    }
    let change = |file: &Value| {
        let what = match file["patch"].as_str() {
            // Not the lines around them: another update may have changed those.
            Some(patch) => patch.lines().filter(|line| line.starts_with(['+', '-'])).collect::<Vec<_>>().join("\n"),
            None if or_content => format!("content {}", file["sha"].as_str()?),
            None => return None,
        };
        Some((text(&file["filename"]), text(&file["previous_filename"]), text(&file["status"]), what))
    };
    let mut all: Vec<Change> = files.iter().map(change).collect::<Option<_>>()?;
    all.sort();
    Some(all)
}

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
pub(in crate::github) fn made_by(commit: &Value, login: &str) -> bool {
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
    let old = compared(client, repo, merged, first).await?;
    let new = compared(client, repo, merged, &text(&last["sha"])).await?;
    let (Some(before), Some(after)) = (changes(&old["files"], true), changes(&new["files"], true)) else {
        return Ok(false);
    };
    if before != after {
        return Ok(false);
    }
    // The lines do not say where they are. A file that the base branch left
    // alone has to be the same as a whole.
    let moved = differing(&old["files"], &new["files"]);
    if moved.is_empty() {
        return Ok(true);
    }
    let brought = compared(client, repo, &text(&old["merge_base_commit"]["sha"]), merged).await?;
    let brought = items(&brought["files"]);
    Ok(brought.len() < MAX_FILES && moved.iter().all(|name| brought.iter().any(|file| file["filename"] == **name)))
}

/// Whether Dependabot only moved its commit to a newer base: both are its own
/// and change the same lines.
pub(super) async fn same_change(client: &Installation, repo: &Repo, old: &str, new: &str) -> ApiResult<bool> {
    let old = match client.commit(repo, old).await {
        // GitHub forgets a commit that is on no branch any more.
        Err(error) if error.is(404) || error.is(422) => return Ok(false),
        old => old?,
    };
    let new = client.commit(repo, new).await?;
    let lines = |commit: &Value| {
        let is_own = made_by(commit, DEPENDABOT) && items(&commit["parents"]).len() == 1;
        is_own.then(|| changes(&commit["files"], false)).flatten()
    };
    let before = lines(&old);
    Ok(before.is_some() && before == lines(&new))
}

/// A file, what happened to it, and its changed lines.
type Change = (String, String, String, String);

/// GitHub's answer to what `head` changes since it left `base`.
async fn compared(client: &Installation, repo: &Repo, base: &str, head: &str) -> ApiResult<Value> {
    let range = format!("{}...{}", encoded(base), encoded(head));
    client.get(&format!("/repos/{}/compare/{range}", repo.as_str()), "comparing the commits").await
}

/// The names of the files of `new` whose content is not the one in `old`.
fn differing<'a>(old: &Value, new: &'a Value) -> Vec<&'a Value> {
    let is_same = |file: &Value| {
        file["sha"].is_string()
            && items(old).iter().any(|other| other["filename"] == file["filename"] && other["sha"] == file["sha"])
    };
    items(new).iter().filter(|file| !is_same(file)).map(|file| &file["filename"]).collect()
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

//! Bringing a pull request's branch up to date with its base branch.
//!
//! Without a conflict GitHub merges. When both sides changed manifests and lock
//! files, carrier merges those itself ([`lock`], [`manifest`]), without a
//! package manager, and commits the result with both sides as parents. Anything
//! else is reported and left as it is. A branch is only ever moved forward.

mod access;
mod cargo_lock;
mod entries;
mod git;
mod lock;
mod manifest;
mod npm_lock;
mod resolve;
mod text;
mod toml;
mod tree;
mod upload;
mod uv_lock;

use carrier_core::Value;
use serde::{Deserialize, Serialize};

use super::api::{Installation, Repo};
use super::policy::is_protected;
use super::pull_guard::{state_of, PullState};
use crate::shared::http::{ApiError, ApiResult};
use crate::shared::json::text;
use tree::{Commits, Conflict, Merge, Resolutions};

pub(crate) use access::AgentAccess;
pub(crate) use resolve::ResolveTool;
pub(crate) use upload::{Plan, UploadTool};

/// How often one step starts over because the branch or GitHub's view of it
/// changed under it.
const MAX_STARTS: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    UpToDate,
    /// GitHub merged the base branch.
    Updated,
    /// Carrier merged manifests and lock files.
    Merged,
    /// Nothing was changed; `reason` says why.
    Conflict,
}

/// How a branch stands.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Report {
    pub status: Status,
    pub head_sha: String,
    /// The files somebody must decide about.
    pub conflicts: Vec<String>,
    pub reason: Option<String>,
}

/// Between two looks: whether a new head is awaited, and since which one.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Progress {
    starts: u32,
    awaited: Option<Awaited>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Awaited {
    /// The head before.
    from: String,
    /// The commit of the base branch that the new head must contain.
    base: String,
    status: Status,
}

pub(super) enum Look {
    Done(Report),
    /// The pull request was closed or merged.
    Over(String),
    Again(Progress),
}

/// A pull request's two branches.
struct Branches {
    head: String,
    head_sha: String,
    base: String,
}

impl Branches {
    /// The reason when carrier must not write to the head branch.
    async fn of(client: &Installation, repo: &Repo, pr: &Value) -> ApiResult<Result<Self, String>> {
        let branches =
            Self { head: text(&pr["head"]["ref"]), head_sha: text(&pr["head"]["sha"]), base: text(&pr["base"]["ref"]) };
        if !text(&pr["head"]["repo"]["full_name"]).eq_ignore_ascii_case(repo.as_str()) {
            return Ok(Err("the branch is in another repository, where carrier does not write".into()));
        }
        if is_protected(&branches.head) || client.is_branch_protected(repo, &branches.head).await? {
            return Ok(Err(format!("'{}' is a protected branch", branches.head)));
        }
        Ok(Ok(branches))
    }

    fn message(&self) -> String {
        format!("Merge branch '{}' into {}", self.base, self.head)
    }
}

fn conflict(head_sha: String, conflicts: Vec<String>, reason: String) -> Look {
    Look::Done(Report { status: Status::Conflict, head_sha, conflicts, reason: Some(reason) })
}

/// Whether GitHub refused for good, not because something moved.
fn is_forbidden(error: &ApiError) -> bool {
    error.is(403) || error.is(404)
}

fn no_permission(error: &ApiError) -> String {
    format!(
        "{error}. The GitHub App needs the permission Contents: write, and Workflows: write when the base branch \
         changed files in .github/workflows"
    )
}

fn explain(conflicts: &[Conflict]) -> String {
    let lines =
        conflicts
            .iter()
            .map(|c| if c.path.is_empty() { c.reason.clone() } else { format!("{}: {}", c.path, c.reason) });
    lines.collect::<Vec<_>>().join("; ")
}

fn paths(conflicts: Vec<Conflict>) -> Vec<String> {
    conflicts.into_iter().map(|c| c.path).filter(|path| !path.is_empty()).collect()
}

/// One look at the pull request, and the next thing to do about it.
pub(super) async fn look(client: &Installation, repo: &Repo, number: u64, progress: Progress) -> ApiResult<Look> {
    let pr = client.pull(repo, number).await?;
    if let PullState::Over(reason) = state_of(&pr, repo, number) {
        return Ok(Look::Over(reason));
    }
    let head_sha = text(&pr["head"]["sha"]);
    if let Some(awaited) = &progress.awaited {
        if awaited.from == head_sha {
            return Ok(Look::Again(progress));
        }
        if client.compare(repo, &awaited.base, &head_sha).await?.behind == 0 {
            return Ok(Look::Done(Report { status: awaited.status, head_sha, conflicts: Vec::new(), reason: None }));
        }
        // Somebody else moved it.
    }
    let base_sha = client.branch_sha(repo, &text(&pr["base"]["ref"])).await?;
    let compared = client.compare(repo, &base_sha, &head_sha).await?;
    if compared.behind == 0 {
        let status = Status::UpToDate;
        return Ok(Look::Done(Report { status, head_sha, conflicts: Vec::new(), reason: None }));
    }
    let branches = match Branches::of(client, repo, &pr).await? {
        Ok(branches) => branches,
        Err(reason) => return Ok(conflict(head_sha, Vec::new(), reason)),
    };
    let commits = Commits { base: compared.merge_base, ours: head_sha.clone(), theirs: base_sha };
    let (tried, status) = match pr["mergeable"].as_bool() {
        // GitHub is still looking.
        None => return Ok(Look::Again(Progress { awaited: None, ..progress })),
        Some(true) => (client.update_branch(repo, number, &head_sha).await, Status::Updated),
        Some(false) => match tree::merge(client, repo, &commits, &Resolutions::new()).await? {
            Merge::Conflicts(found) => {
                let reason = explain(&found);
                return Ok(conflict(head_sha, paths(found), reason));
            }
            Merge::Clean(merged) => {
                let mut message = branches.message();
                if !merged.combined.is_empty() {
                    message += &format!("\n\nMerged by carrier: {}", merged.combined.join(", "));
                }
                (write(client, repo, &branches, &commits, merged, &message).await.map(drop), Status::Merged)
            }
        },
    };
    let starts = progress.starts + 1;
    match tried {
        Ok(()) => {
            let awaited = Awaited { from: head_sha, base: commits.theirs, status };
            Ok(Look::Again(Progress { starts, awaited: Some(awaited) }))
        }
        Err(error) if is_forbidden(&error) => Ok(conflict(head_sha, Vec::new(), no_permission(&error))),
        // The head moved, or GitHub found a conflict it did not know of: start
        // over, unless that does not help.
        Err(error) if error.status.is_some_and(|s| (400..500).contains(&s) && s != 429) => Ok(if starts < MAX_STARTS {
            Look::Again(Progress { starts, awaited: None })
        } else {
            conflict(head_sha, Vec::new(), error.to_string())
        }),
        Err(error) => Err(error),
    }
}

/// Commit the merge and move the branch to it; the commit.
async fn write(
    client: &Installation,
    repo: &Repo,
    branches: &Branches,
    commits: &Commits,
    merged: tree::Merged,
    message: &str,
) -> ApiResult<String> {
    let commit = tree::commit(client, repo, commits, merged, message).await?;
    client.move_branch(repo, &branches.head, &commit).await?;
    tracing::info!(repo = repo.as_str(), branch = branches.head, commit, "GitHub: merged the base branch");
    Ok(commit)
}

#[cfg(test)]
mod tests;

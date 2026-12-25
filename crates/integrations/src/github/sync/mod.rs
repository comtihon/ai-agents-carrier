//! Bringing a pull request's branch up to date with its base branch.
//!
//! Without a conflict GitHub merges. When both sides changed manifests and lock
//! files, carrier merges those itself ([`lock`], [`manifest`]), without a
//! package manager, and commits the result with both sides as parents. Anything
//! else is reported and left as it is. A branch is only ever moved forward.

mod access;
mod cargo_lock;
mod change;
mod entries;
mod forward;
mod git;
mod lock;
mod manifest;
mod npm_lock;
mod resolve;
mod text;
mod toml;
mod tree;
mod upload;
mod upstream;
mod uv_lock;
mod workflows;

use std::future::Future;

use carrier_core::Value;
use serde::{Deserialize, Serialize};

use super::api::{Installation, Repo};
use super::apps::Needs;
use super::forks::BRANCH;
use super::policy::is_protected;
use super::pull_guard::{state_of, PullState};
use super::settings::GitHub;
use crate::shared::http::{ApiError, ApiResult};
use crate::shared::json::text;
use tree::{Conflict, Merge, Resolutions};
use workflows::{brings_workflows, merge_into_update};

pub(crate) use access::AgentAccess;
pub(super) use change::{Answer, Incoming, Kind, Policy, Task};
pub(super) use forward::forward;
#[cfg(test)]
pub(super) use git::Entry;
pub(super) use git::Tree;
pub(crate) use resolve::ResolveTool;
pub(super) use tree::Commits;
pub(crate) use upload::{Plan, UploadTool};
pub(super) use upstream::{disputed, News};

/// For an agent that would have to push a workflow file.
const PROPOSE: &str = "agents may not change workflow files. Leave the file out and report the exact edits as \
                       `proposed_change` in your answer; for a file in conflict they are about the base branch's \
                       version. If your answer has no such field, say what a person has to change there";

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

    /// What the base branch would make of the head.
    async fn merge(&self, client: &Installation, repo: &Repo, commits: &Commits) -> ApiResult<Merge> {
        if self.head.starts_with(BRANCH) {
            return merge_into_update(client, repo, commits).await;
        }
        tree::merge(client, repo, commits, &Resolutions::new()).await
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

/// Whether the App was refused for want of the permission Workflows.
fn may_lack_workflows(error: &ApiError) -> bool {
    is_forbidden(error) || error.is(422) && error.to_string().contains("workflow")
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

/// Which Apps write. Everything is read with the main one.
pub(super) struct Writers<'a> {
    pub github: &'a GitHub,
    /// Writes instead of the main App.
    pub app: Option<&'a str>,
    /// Writes when that is refused because of workflow files, which the base
    /// branch has already.
    pub fallback: Option<&'a str>,
}

impl Writers<'_> {
    /// Write what `theirs` of `commits` has.
    pub(super) async fn write<F, W>(
        &self,
        main: &Installation,
        repo: &Repo,
        commits: &Commits,
        write: F,
    ) -> ApiResult<()>
    where
        F: Fn(Installation) -> W,
        W: Future<Output = ApiResult<()>>,
    {
        let writer = match self.app {
            None => main.clone(),
            Some(_) => self.named(self.app, main, repo, &Needs::COMMIT).await?,
        };
        match write(writer).await {
            Err(error) => self.again(main, repo, commits, error, write).await,
            Ok(()) => Ok(()),
        }
    }

    /// Write once more with the fallback App if `error` says that the first one
    /// may not write the workflow files `theirs` of `commits` brings.
    async fn again<F, W>(
        &self,
        main: &Installation,
        repo: &Repo,
        commits: &Commits,
        error: ApiError,
        write: F,
    ) -> ApiResult<()>
    where
        F: FnOnce(Installation) -> W,
        W: Future<Output = ApiResult<()>>,
    {
        let may_help = self.fallback.is_some() && may_lack_workflows(&error);
        // Not known is no reason to give up: GitHub checks the other App as well.
        if !may_help || brings_workflows(main, repo, commits).await? == Some(false) {
            return Err(error);
        }
        match self.named(self.fallback, main, repo, &Needs::WORKFLOWS).await {
            Ok(writer) => write(writer).await,
            Err(why) if why.is(403) => Err(ApiError::refused(403, format!("{error}; {why}"))),
            Err(other) => Err(other),
        }
    }

    async fn named(
        &self,
        app: Option<&str>,
        main: &Installation,
        repo: &Repo,
        needs: &Needs,
    ) -> ApiResult<Installation> {
        self.github.writer(app, main, repo, needs).await?.map_err(|why| ApiError::refused(403, why))
    }
}

/// What brings the branch up to date.
enum Update {
    /// GitHub merges.
    Theirs,
    /// Carrier commits its own merge.
    Ours(tree::Merged),
}

impl Update {
    fn status(&self) -> Status {
        match self {
            Self::Theirs => Status::Updated,
            Self::Ours(_) => Status::Merged,
        }
    }

    async fn write(&self, writer: &Installation, repo: &Repo, branches: &Branches, commits: &Commits) -> ApiResult<()> {
        let mut message = branches.message();
        match self {
            Self::Theirs => writer.merge_into(repo, &branches.head, &commits.theirs, &message).await,
            Self::Ours(merged) => {
                if !merged.combined.is_empty() {
                    message += &format!("\n\nMerged by carrier: {}", merged.combined.join(", "));
                }
                write(writer, repo, branches, commits, merged, &message).await.map(drop)
            }
        }
    }
}

/// Whether the pull request and its base branch both changed workflow files.
/// The `GITHUB_TOKEN` of a workflow is refused such a merge until the branch
/// is up to date. `None` when GitHub does not list all files.
pub(super) async fn workflows_outdated(
    client: &Installation,
    repo: &Repo,
    base: &str,
    head_sha: &str,
) -> ApiResult<Option<bool>> {
    let base_sha = client.branch_sha(repo, base).await?;
    let compared = client.compare(repo, &base_sha, head_sha).await?;
    if compared.behind == 0 {
        return Ok(Some(false));
    }
    let trees = tokio::try_join!(
        client.tree(repo, &compared.merge_base),
        client.tree(repo, head_sha),
        client.tree(repo, &base_sha)
    )?;
    let (Some((_, last)), Some((_, head)), Some((_, base))) = trees else { return Ok(None) };
    Ok(Some(change::workflows_differ(&last, &head) && change::workflows_differ(&last, &base)))
}

/// One look at the pull request, and the next thing to do about it.
pub(super) async fn look(
    client: &Installation,
    writers: &Writers<'_>,
    repo: &Repo,
    number: u64,
    progress: Progress,
) -> ApiResult<Look> {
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
    let update = match pr["mergeable"].as_bool() {
        // GitHub is still looking.
        None => return Ok(Look::Again(Progress { awaited: None, ..progress })),
        Some(true) => Update::Theirs,
        Some(false) => match branches.merge(client, repo, &commits).await? {
            Merge::Conflicts(found) => {
                if progress.starts < MAX_STARTS
                    && workflows::bring_ahead((client, writers), repo, &branches, &commits, &found).await?
                {
                    // The new head still lacks the merge, so the next look goes on with it.
                    let awaited = Awaited { from: head_sha, base: commits.theirs, status: Status::Merged };
                    return Ok(Look::Again(Progress { starts: progress.starts + 1, awaited: Some(awaited) }));
                }
                let reason = explain(&found);
                return Ok(conflict(head_sha, paths(found), reason));
            }
            Merge::Clean(merged) => Update::Ours(merged),
        },
    };
    let tried = match (writers.app, &update) {
        (None, Update::Theirs) => client.update_branch(repo, number, &head_sha).await,
        (None, Update::Ours(_)) => update.write(client, repo, &branches, &commits).await,
        (app, _) => match writers.github.writer(app, client, repo, &Needs::COMMIT).await? {
            Ok(writer) => update.write(&writer, repo, &branches, &commits).await,
            Err(reason) => return Ok(conflict(head_sha, Vec::new(), reason)),
        },
    };
    let tried = match tried {
        Err(error) => {
            let (update, branches, commits) = (&update, &branches, &commits);
            let write = |writer: Installation| async move { update.write(&writer, repo, branches, commits).await };
            writers.again(client, repo, commits, error, write).await
        }
        Ok(()) => Ok(()),
    };
    let status = update.status();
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
    merged: &tree::Merged,
    message: &str,
) -> ApiResult<String> {
    let commit = tree::commit(client, repo, commits, merged, message).await?;
    client.move_branch(repo, &branches.head, &commit).await?;
    tracing::info!(repo = repo.as_str(), branch = branches.head, commit, "GitHub: merged the base branch");
    Ok(commit)
}

#[cfg(test)]
mod tests;

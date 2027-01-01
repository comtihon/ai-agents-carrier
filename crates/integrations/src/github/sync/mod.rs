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
mod settled;
mod sides;
mod text;
mod toml;
mod tree;
mod upload;
mod upstream;
mod uv_lock;

use std::future::Future;

use carrier_core::model::WorkflowRef;
use carrier_core::{Error, Value};
use serde::{Deserialize, Serialize};

use super::api::{Installation, Repo};
use super::apps::Needs;
use super::forks::BRANCH;
use super::limits::{is_limit, Place, Unusable, Use};
use super::pull_guard::{state_of, PullState};
use super::settings::GitHub;
use crate::shared::http::{ApiError, ApiResult};
use crate::shared::json::text;
use settled::Settled;
use sides::{commit_checked, Sides};
use tree::{Conflict, Resolutions};

pub(crate) use access::AgentAccess;
pub(super) use change::{Answer, Approval, Kind, Policy, Review, Task};
pub(super) use forward::forward;
#[cfg(test)]
pub(super) use git::Entry;
pub(super) use git::Tree;
pub(crate) use resolve::{Called, MergePlan, ResolveTool};
pub(super) use tree::Commits;
pub(crate) use upload::{Plan, UploadTool};
pub(super) use upstream::{left_out, LeftOut, News};

/// For an agent that would have to push a workflow file.
const PROPOSE: &str = "agents may not change workflow files. Leave the file out and report the exact edits as \
                       `proposed_change` in your answer; for a file in conflict they are about the base branch's \
                       version. While a workflow file is in conflict, they may also update what this pull request \
                       updates, to the same version, in workflow files that only the base branch has. If your answer has no such field, say what a person has to change there";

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
    /// The commit of the base branch it was compared or merged with.
    pub base_sha: String,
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
        if client.is_branch_protected(repo, &branches.head).await? {
            return Ok(Err(format!("'{}' is a protected branch", branches.head)));
        }
        Ok(Ok(branches))
    }

    /// Whether upstream's changes of a fork are on the head branch: then no
    /// merge gets there before carrier saw what Actions would run of it. The
    /// name is enough here: whoever opened it, it gets more care, not less.
    fn is_fork_update(&self) -> bool {
        self.head.starts_with(BRANCH)
    }

    fn message(&self) -> String {
        format!("Merge branch '{}' into {}", self.base, self.head)
    }
}

/// `sides`: the head and the commit of the base branch.
fn conflict(sides: (String, String), conflicts: Vec<String>, reason: String) -> Look {
    let (head_sha, base_sha) = sides;
    Look::Done(Report { status: Status::Conflict, head_sha, base_sha, conflicts, reason: Some(reason) })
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
    /// branch or the pull request has already.
    pub fallback: Option<&'a str>,
    /// For the limits of both: the workflow that names them, and what they write.
    pub workflow: Option<&'a WorkflowRef>,
    pub place: Place<'a>,
}

impl Writers<'_> {
    /// Write what `theirs` of `commits` has.
    pub(super) async fn write<T, F, W>(
        &self,
        main: &Installation,
        repo: &Repo,
        commits: &Commits,
        write: F,
    ) -> ApiResult<T>
    where
        F: Fn(Installation) -> W,
        W: Future<Output = ApiResult<T>>,
    {
        let writer = match self.app {
            None => main.clone(),
            Some(_) => self.named(self.app, main, repo, &Needs::COMMIT).await?,
        };
        match write(writer).await {
            Err(error) => self.again(main, repo, commits, error, write).await,
            written => written,
        }
    }

    /// Write once more with the fallback App if `error` says that the first one
    /// may not write the workflow files a merge of `commits` has.
    async fn again<T, F, W>(
        &self,
        main: &Installation,
        repo: &Repo,
        commits: &Commits,
        error: ApiError,
        write: F,
    ) -> ApiResult<T>
    where
        F: FnOnce(Installation) -> W,
        W: Future<Output = ApiResult<T>>,
    {
        let may_help = self.fallback.is_some() && may_lack_workflows(&error);
        // Not known is no reason to give up: GitHub checks the other App as well.
        if !may_help || Sides::of(main, repo, commits).await?.is_some_and(|sides| !sides.touches_workflows()) {
            return Err(error);
        }
        match self.named(self.fallback, main, repo, &Needs::WORKFLOWS).await {
            Ok(writer) => write(writer).await,
            Err(why) if why.is(403) => Err(ApiError::refused(403, format!("{error}; {why}"))),
            Err(why) if is_limit(&why) => Err(Error::Forbidden(format!("{error}; {why}")).into()),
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
        self.github.writer(self.wanted(app), main, repo, needs).await?.map_err(|why| match why {
            Unusable::Lacking(why) => ApiError::refused(403, why),
            // No branch in conflict, which the workflow would go on with.
            limited @ Unusable::Limited(_) => Error::from(limited).into(),
        })
    }

    fn wanted<'a>(&'a self, app: Option<&'a str>) -> Option<Use<'a>> {
        app.map(|app| Use { app, workflow: self.workflow, place: self.place })
    }
}

/// What brings the branch up to date.
enum Update {
    /// GitHub merges.
    Theirs,
    /// Carrier commits its own merge.
    Ours(tree::Merged),
    /// Carrier commits a merge in the update of a fork.
    Settled(tree::Merged, Box<Settled>),
}

impl Update {
    /// How `commits` can be merged; the inner error is what is in conflict.
    async fn of(
        client: &Installation,
        repo: &Repo,
        branches: &Branches,
        commits: &Commits,
        pr: &Value,
        is_mergeable: bool,
    ) -> ApiResult<Result<Self, Vec<Conflict>>> {
        if branches.is_fork_update() {
            let tested = Some(text(&pr["merge_commit_sha"])).filter(|sha| is_mergeable && !sha.is_empty());
            let Some(settled) = Settled::into_update(client, repo, commits).await? else {
                return Ok(Err(vec![Conflict::unlisted()]));
            };
            let merged = settled.merge(client, repo, commits, tested.as_deref()).await?;
            return Ok(merged.into_result().map(|merged| Self::Settled(merged, Box::new(settled))));
        }
        if is_mergeable {
            return Ok(Ok(Self::Theirs));
        }
        Ok(tree::merge(client, repo, commits, &Resolutions::new()).await?.into_result().map(Self::Ours))
    }

    fn status(&self) -> Status {
        match self {
            Self::Theirs => Status::Updated,
            Self::Ours(_) | Self::Settled(..) => Status::Merged,
        }
    }

    async fn write(
        &self,
        (client, writer): (&Installation, &Installation),
        repo: &Repo,
        branches: &Branches,
        commits: &Commits,
    ) -> ApiResult<()> {
        let mut message = branches.message();
        if let Self::Ours(merged) | Self::Settled(merged, _) = self {
            if !merged.combined.is_empty() {
                message += &format!("\n\nMerged by carrier: {}", merged.combined.join(", "));
            }
        }
        match self {
            Self::Theirs => writer.merge_into(repo, &branches.head, &commits.theirs, &message).await,
            Self::Ours(merged) => write(writer, repo, branches, commits, merged, &message).await.map(drop),
            Self::Settled(merged, settled) => {
                let check = |files: &Tree| settled.check(files);
                let written =
                    commit_checked((client, writer), repo, &branches.head, commits, (merged, &message), check).await?;
                written.map(drop).map_err(|why| ApiError::refused(409, format!("nothing was committed: {why}")))
            }
        }
    }
}

/// Whether a file of this name is written by a resolver.
pub(super) fn is_lock_file(name: &str) -> bool {
    lock::merger(name).is_some()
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
            let (status, base_sha) = (awaited.status, awaited.base.clone());
            return Ok(Look::Done(Report { status, head_sha, base_sha, conflicts: Vec::new(), reason: None }));
        }
        // Somebody else moved it.
    }
    let base_sha = client.branch_sha(repo, &text(&pr["base"]["ref"])).await?;
    let compared = client.compare(repo, &base_sha, &head_sha).await?;
    if compared.behind == 0 {
        let status = Status::UpToDate;
        return Ok(Look::Done(Report { status, head_sha, base_sha, conflicts: Vec::new(), reason: None }));
    }
    let branches = match Branches::of(client, repo, &pr).await? {
        Ok(branches) => branches,
        Err(reason) => return Ok(conflict((head_sha, base_sha), Vec::new(), reason)),
    };
    let commits = Commits { base: compared.merge_base, ours: head_sha.clone(), theirs: base_sha };
    // GitHub is still looking.
    let Some(is_mergeable) = pr["mergeable"].as_bool() else {
        return Ok(Look::Again(Progress { awaited: None, ..progress }));
    };
    let update = match Update::of(client, repo, &branches, &commits, &pr, is_mergeable).await? {
        Ok(update) => update,
        Err(found) => {
            let reason = explain(&found);
            return Ok(conflict((head_sha, commits.theirs), paths(found), reason));
        }
    };
    let tried = match (writers.app, &update) {
        (None, Update::Theirs) => client.update_branch(repo, number, &head_sha).await,
        (None, _) => update.write((client, client), repo, &branches, &commits).await,
        (app, _) => match writers.github.writer(writers.wanted(app), client, repo, &Needs::COMMIT).await? {
            Ok(writer) => update.write((client, &writer), repo, &branches, &commits).await,
            Err(Unusable::Lacking(reason)) => return Ok(conflict((head_sha, commits.theirs), Vec::new(), reason)),
            Err(limited) => return Err(Error::from(limited).into()),
        },
    };
    let tried = match tried {
        Err(error) => {
            let (update, branches, commits) = (&update, &branches, &commits);
            let write =
                |writer: Installation| async move { update.write((client, &writer), repo, branches, commits).await };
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
        Err(error) if is_forbidden(&error) => {
            Ok(conflict((head_sha, commits.theirs), Vec::new(), no_permission(&error)))
        }
        // The head moved, or GitHub found a conflict it did not know of: start
        // over, unless that does not help.
        Err(error) if error.status.is_some_and(|s| (400..500).contains(&s) && s != 429) => Ok(if starts < MAX_STARTS {
            Look::Again(Progress { starts, awaited: None })
        } else {
            conflict((head_sha, commits.theirs), Vec::new(), error.to_string())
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

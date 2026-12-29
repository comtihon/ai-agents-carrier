//! `merge_base_branch`: how an agent finishes a merge that carrier could not
//! decide.
//!
//! GitHub's own tools only make commits with one parent, which leaves the pull
//! request in conflict. This tool belongs to the brokered GitHub server and
//! writes with the token the agent's grant is narrowed to.
//!
//! Files too large to be tool arguments follow in a request from the agent's
//! shell, as those of `upload_files` do.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use carrier_core::{json, Error, Object, Result, Value};
use serde::{Deserialize, Serialize};

use super::change::is_workflow;
use super::tree::{self, Commits, Merge, Merged, Resolution, Resolutions};
use super::upload::{by_path, check_plain, refused};
use super::{
    commit_checked, explain, is_forbidden, no_permission, write, AgentAccess, Branches, Settled, Sides, Tree, PROPOSE,
};
use crate::github::api::{Installation, Repo};
use crate::github::apps::{Needs, MAIN};
use crate::github::limits::{Place, Use};
use crate::shared::http::ApiError;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Resolved {
    path: String,
    content: Option<String>,
    #[serde(default)]
    delete: bool,
    #[serde(default)]
    upload: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    owner: String,
    repo: String,
    #[serde(rename = "pullNumber")]
    pull_number: u64,
    head_sha: Option<String>,
    base_sha: Option<String>,
    #[serde(default)]
    files: Vec<Resolved>,
}

static DESCRIPTION: LazyLock<Value> = LazyLock::new(|| {
    let text = |what: &str| json!({"type": "string", "description": what});
    json!({
        "name": ResolveTool::NAME,
        "description": "Merge the base branch into a pull request's branch as a real merge commit. Call it without \
            files first: it changes nothing and returns head_sha, base_sha, merge_base_sha and the files in conflict \
            (manifests and lock files that can be merged safely are not among them, nor are workflow files that only \
            the base branch changed: carrier brings those along). Read each file at those commits, \
            then call it again with the same head_sha and base_sha and the complete new content of every file in \
            conflict. For a large or generated file such as a lock file give upload: true instead of content: the \
            answer is then a shell command that sends those files from your checkout and commits the merge. \
            Use this instead of pushing the resolved files, which leaves the conflict in place. Files in \
            .github/workflows are refused.",
        "inputSchema": {
            "type": "object",
            "required": ["owner", "repo", "pullNumber"],
            "additionalProperties": false,
            "properties": {
                "owner": text("Repository owner"),
                "repo": text("Repository name"),
                "pullNumber": {"type": "integer", "description": "Pull request number"},
                "head_sha": text("head_sha of the first call; required with files"),
                "base_sha": text("base_sha of the first call; required with files"),
                "files": {
                    "type": "array",
                    "description": "One entry for every file in conflict",
                    "items": {
                        "type": "object",
                        "required": ["path"],
                        "additionalProperties": false,
                        "properties": {
                            "path": text("Path in the repository"),
                            "content": text("The whole file as it should be, without conflict markers"),
                            "delete": {"type": "boolean", "description": "Delete the file instead"},
                            "upload": {"type": "boolean", "description": "Send the file from your checkout instead, \
                                as it is there"},
                        },
                    },
                },
            },
        },
    })
});

/// A merge that was checked and lacks only the contents of some files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MergePlan {
    merge: Arguments,
}

impl MergePlan {
    /// Name of each part to send, and the path it is the content of.
    pub fn parts(&self) -> impl Iterator<Item = (String, &str)> {
        let sent = self.merge.files.iter().enumerate().filter(|(_, file)| file.upload);
        sent.map(|(at, file)| (format!("file{at}"), file.path.as_str()))
    }
}

/// What a call came to.
pub(crate) enum Called {
    Answer(Value),
    /// The files are still to come.
    Waits(MergePlan),
}

/// Ids of the blobs the uploaded files became, by path.
pub(crate) type Stored = BTreeMap<String, String>;

/// Commits a merge that has workflow files, which the agent may not push.
struct Stronger<'a> {
    app: &'a str,
    writer: Installation,
    sides: Sides,
}

/// The tool for agents with this access.
pub(crate) struct ResolveTool<'a>(pub AgentAccess<'a>);

impl ResolveTool<'_> {
    pub const NAME: &'static str = "merge_base_branch";

    /// The tool as `tools/list` shows it.
    pub fn description() -> Value {
        DESCRIPTION.clone()
    }

    /// The answer, or what the agent must do differently.
    pub async fn call(&self, arguments: Object) -> Result<Called> {
        let arguments: Arguments = serde_json::from_value(arguments.into())
            .map_err(|error| Error::Invalid(format!("{}: {error}", Self::NAME)))?;
        self.merge(arguments, None).await
    }

    /// Store the parts [`MergePlan::parts`] names. Nothing is committed.
    pub async fn store(&self, plan: &MergePlan, parts: BTreeMap<String, Vec<u8>>) -> Result<Stored> {
        let contents = by_path(plan.parts(), parts)?;
        for (path, content) in &contents {
            if std::str::from_utf8(content).is_ok_and(has_markers) {
                return Err(marked(path));
            }
        }
        let merge = &plan.merge;
        let repo = self.0.repo(&format!("{}/{}", merge.owner, merge.repo))?;
        let (client, branches) = self.0.branches(&repo, merge.pull_number).await?;
        if merge.head_sha.as_ref() != Some(&branches.head_sha) {
            return Err(moved(&branches.head_sha));
        }
        let mut stored = Stored::new();
        for (path, content) in contents {
            stored.insert(path.to_owned(), client.create_blob(&repo, &content).await.map_err(refused)?);
        }
        Ok(stored)
    }

    /// Commit the merge with the files [`Self::store`] stored.
    pub async fn finish(&self, plan: MergePlan, stored: &Stored) -> Result<Value> {
        match self.merge(plan.merge, Some(stored)).await? {
            Called::Answer(answer) => Ok(answer),
            Called::Waits(_) => Err(Error::internal("a merge waits for files it has")),
        }
    }

    /// Without `stored`, a merge with files to upload is only checked.
    async fn merge(&self, arguments: Arguments, stored: Option<&Stored>) -> Result<Called> {
        let repo = self.0.repo(&format!("{}/{}", arguments.owner, arguments.repo))?;
        let waits = stored.is_none() && arguments.files.iter().any(|file| file.upload);
        let plan = waits.then(|| MergePlan { merge: arguments.clone() });
        let mut resolutions = Resolutions::new();
        let mut seen = BTreeSet::new();
        for file in arguments.files {
            if !seen.insert(file.path.clone()) {
                return Err(Error::Invalid(format!("{} is named twice", file.path)));
            }
            let resolution = match (file.content, file.delete, file.upload) {
                (Some(content), false, false) if has_markers(&content) => return Err(marked(&file.path)),
                (Some(content), false, false) => Resolution::Content(content),
                (None, true, false) => Resolution::Delete,
                (None, false, true) => {
                    check_plain(&file.path)?;
                    Resolution::Stored(stored.and_then(|ids| ids.get(&file.path)).cloned().unwrap_or_default())
                }
                _ => {
                    let why = "give either content, delete: true or upload: true";
                    return Err(Error::Invalid(format!("{}: {why}", file.path)));
                }
            };
            if is_workflow(&file.path) && !self.0.can_change_workflows() {
                return Err(Error::Forbidden(format!("{}: {PROPOSE}", file.path)));
            }
            resolutions.insert(file.path, resolution);
        }

        let (client, branches) = self.0.branches(&repo, arguments.pull_number).await?;
        let tip = client.branch_sha(&repo, &branches.base).await?;
        let base_sha = arguments.base_sha.unwrap_or_else(|| tip.clone());
        // Contents are about exactly these two commits.
        let writes = !resolutions.is_empty() || arguments.head_sha.is_some();
        if writes && arguments.head_sha.as_ref() != Some(&branches.head_sha) {
            return Err(moved(&branches.head_sha));
        }
        if base_sha != tip && client.compare(&repo, &base_sha, &tip).await?.behind != 0 {
            return Err(Error::Invalid(format!("base_sha is not a commit of '{}'", branches.base)));
        }
        let compared = client.compare(&repo, &base_sha, &branches.head_sha).await?;
        if compared.behind == 0 {
            return Ok(Called::Answer(json!({"status": "up_to_date", "head_sha": branches.head_sha})));
        }
        let commits = Commits { base: compared.merge_base, ours: branches.head_sha.clone(), theirs: base_sha };
        // GitHub would refuse the merge at the end, after all the work.
        let stronger = self.stronger(&client, &repo, (&commits, &tip), arguments.pull_number).await?;
        let mut decided = Resolutions::new();
        if branches.is_fork_update() {
            // As `sync_branch` does; else these conflicts would need a person.
            decided = Settled::into_update(&client, &repo, &commits).await?.map(|m| m.decided).unwrap_or_default();
            resolutions.extend(decided.clone());
        }
        let merged = match tree::merge(&client, &repo, &commits, &resolutions).await? {
            Merge::Clean(merged) => merged,
            Merge::Conflicts(found) if stronger.is_some() && found.iter().any(|c| is_workflow(&c.path)) => {
                return Err(self.refuse_workflows(&client, &repo, &commits, None).await?);
            }
            Merge::Conflicts(conflicts) => {
                return Ok(Called::Answer(json!({
                    "status": "conflict", "head_sha": commits.ours, "base_sha": commits.theirs,
                    "merge_base_sha": commits.base, "reason": explain(&conflicts), "conflicts": conflicts,
                })));
            }
        };
        if !writes {
            return Ok(Called::Answer(json!({
                "status": "ready", "head_sha": commits.ours, "base_sha": commits.theirs,
                "merge_base_sha": commits.base, "conflicts": [],
                "reason": "nothing needs a decision: call the tool again with head_sha and base_sha to commit the merge",
            })));
        }
        if let Some(plan) = plan {
            return Ok(Called::Waits(plan));
        }
        if let Some(stronger) = stronger {
            let commit = stronger.write(&client, &repo, &branches, &commits, &merged, &decided).await?;
            return Ok(Called::Answer(json!({"status": "merged", "head_sha": commit, "app": stronger.app})));
        }
        match write(&client, &repo, &branches, &commits, &merged, &branches.message()).await {
            Ok(commit) => Ok(Called::Answer(json!({"status": "merged", "head_sha": commit}))),
            Err(error) if is_forbidden(&error) => Err(Error::Forbidden(no_permission(&error))),
            Err(error) => Err(error.into()),
        }
    }

    /// Who commits the merge if the agent's token is not enough for the
    /// workflow files in it. An error when that takes a person.
    async fn stronger(
        &self,
        client: &Installation,
        repo: &Repo,
        (commits, tip): (&Commits, &str),
        number: u64,
    ) -> Result<Option<Stronger<'_>>> {
        if self.0.can_change_workflows() {
            return Ok(None);
        }
        let Some(sides) = Sides::of(client, repo, commits).await?.filter(Sides::touches_workflows) else {
            return Ok(None);
        };
        let Some(app) = self.0.fallback_app else {
            if sides.brings_workflows() {
                return Err(self.refuse_workflows(client, repo, commits, None).await?);
            }
            return Ok(None);
        };
        // The agent names the commit: it must not bring back an old workflow.
        if commits.theirs != tip {
            let now = client.tree(repo, tip).await?;
            if !now.is_some_and(|(_, now)| sides.has_workflows_of(&now)) {
                let why = "the base branch changed workflow files after base_sha: call the tool without files again";
                return Err(Error::Conflict(why.into()));
            }
        }
        let wanted = Use { app, workflow: self.0.workflow, place: Place::Head(number) };
        let named = Some(wanted).filter(|wanted| wanted.app != MAIN);
        match self.0.github.writer(named, client, repo, &Needs::WORKFLOWS).await? {
            Ok(writer) => Ok(Some(Stronger { app, writer, sides })),
            Err(why) if sides.brings_workflows() => {
                Err(self.refuse_workflows(client, repo, commits, Some(&why.to_string())).await?)
            }
            // The agent's own token may do, as if no App had been named.
            Err(why) => {
                tracing::info!(repo = repo.as_str(), number, app, %why, "GitHub: a merge goes without the fallback App");
                Ok(None)
            }
        }
    }

    /// What the agent can do instead, by what is in conflict. `why` is what
    /// keeps the App for it from being used.
    async fn refuse_workflows(
        &self,
        client: &Installation,
        repo: &Repo,
        commits: &Commits,
        why: Option<&str>,
    ) -> Result<Error> {
        let found = match tree::merge(client, repo, commits, &Resolutions::new()).await? {
            Merge::Conflicts(found) => found,
            Merge::Clean(_) => Vec::new(),
        };
        let (workflows, others): (Vec<_>, Vec<_>) = found.into_iter().partition(|c| is_workflow(&c.path));
        let changed = "the base branch changed files in .github/workflows, which this merge would bring along";
        let forbidden = format!("agents may not push those{}", why.map(|why| format!(" ({why})")).unwrap_or_default());
        Ok(Error::Forbidden(if !others.is_empty() && !workflows.is_empty() {
            format!(
                "workflow files and others are in conflict, which cannot be resolved one after the other. A person has \
                 to merge the base branch: {}; {}",
                explain(&workflows),
                explain(&others)
            )
        } else if !others.is_empty() {
            format!("{changed}, and {forbidden}. A person has to merge the base branch: {}", explain(&others))
        } else if workflows.is_empty() {
            format!("{changed}, and {forbidden}. Nothing is in conflict: leave the merge to carrier")
        } else {
            format!("{}. {changed}: {PROPOSE}", explain(&workflows))
        }))
    }
}

impl Stronger<'_> {
    /// Commit the merge, after a look at the files it really has.
    async fn write(
        &self,
        client: &Installation,
        repo: &Repo,
        branches: &Branches,
        commits: &Commits,
        merged: &Merged,
        decided: &Resolutions,
    ) -> Result<String> {
        let refused = |error: ApiError| match error.status {
            Some(409 | 422) => {
                Error::Conflict(format!("{error}. If the branch moved, call the tool without files again"))
            }
            _ if is_forbidden(&error) => Error::Forbidden(no_permission(&error)),
            _ => error.into(),
        };
        let check = |files: &Tree| self.sides.check(files, is_workflow, decided);
        let message = branches.message();
        let merge = (merged, message.as_str());
        let written = commit_checked((client, &self.writer), repo, &branches.head, commits, merge, check).await;
        let commit = written.map_err(refused)?.map_err(|why| {
            Error::Forbidden(format!("nothing was committed, a person has to look at the merge: {why}"))
        })?;
        tracing::info!(
            repo = repo.as_str(),
            branch = branches.head,
            app = self.app,
            commit,
            "GitHub: merged the base branch for an agent"
        );
        Ok(commit)
    }
}

fn moved(now: &str) -> Error {
    Error::Conflict(format!("the branch is at {now} now: call the tool without files again"))
}

fn marked(path: &str) -> Error {
    Error::Invalid(format!("{path} still has conflict markers"))
}

fn has_markers(content: &str) -> bool {
    content.lines().any(|line| line.starts_with("<<<<<<< ")) && content.lines().any(|line| line.starts_with(">>>>>>> "))
}

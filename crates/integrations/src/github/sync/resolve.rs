//! `merge_base_branch`: how an agent finishes a merge that carrier could not
//! decide.
//!
//! GitHub's own tools only make commits with one parent, which leaves the pull
//! request in conflict. This tool belongs to the brokered GitHub server and
//! writes with the token the agent's grant is narrowed to.

use std::sync::LazyLock;

use carrier_core::{json, Error, Object, Result, Value};
use serde::Deserialize;

use super::change::is_workflow;
use super::tree::{self, Commits, Merge, Resolution, Resolutions};
use super::{brings_workflows, explain, is_forbidden, no_permission, write, AgentAccess, PROPOSE};
use crate::github::api::{Installation, Repo};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resolved {
    path: String,
    content: Option<String>,
    #[serde(default)]
    delete: bool,
}

#[derive(Deserialize)]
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
            (manifests and lock files that can be merged safely are not among them). Read each file at those commits, \
            then call it again with the same head_sha and base_sha and the complete new content of every file in \
            conflict. Use this instead of pushing the resolved files, which leaves the conflict in place.",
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
                        },
                    },
                },
            },
        },
    })
});

/// The tool for agents with this access.
pub(crate) struct ResolveTool<'a>(pub AgentAccess<'a>);

impl ResolveTool<'_> {
    pub const NAME: &'static str = "merge_base_branch";

    /// The tool as `tools/list` shows it.
    pub fn description() -> Value {
        DESCRIPTION.clone()
    }

    /// The answer, or what the agent must do differently.
    pub async fn call(&self, arguments: Object) -> Result<Value> {
        let arguments: Arguments = serde_json::from_value(arguments.into())
            .map_err(|error| Error::Invalid(format!("{}: {error}", Self::NAME)))?;
        let repo = self.0.repo(&format!("{}/{}", arguments.owner, arguments.repo))?;
        let mut resolutions = Resolutions::new();
        for file in arguments.files {
            let resolution = match (file.content, file.delete) {
                (Some(content), false) if has_markers(&content) => {
                    return Err(Error::Invalid(format!("{} still has conflict markers", file.path)));
                }
                (Some(content), false) => Resolution::Content(content),
                (None, true) => Resolution::Delete,
                _ => return Err(Error::Invalid(format!("{}: give either content or delete: true", file.path))),
            };
            resolutions.insert(file.path, resolution);
        }

        let (client, branches) = self.0.branches(&repo, arguments.pull_number).await?;
        let tip = client.branch_sha(&repo, &branches.base).await?;
        let base_sha = arguments.base_sha.unwrap_or_else(|| tip.clone());
        // Contents are about exactly these two commits.
        let writes = !resolutions.is_empty() || arguments.head_sha.is_some();
        if writes && arguments.head_sha.as_ref() != Some(&branches.head_sha) {
            let now = &branches.head_sha;
            return Err(Error::Conflict(format!("the branch is at {now} now: call the tool without files again")));
        }
        if base_sha != tip && client.compare(&repo, &base_sha, &tip).await?.behind != 0 {
            return Err(Error::Invalid(format!("base_sha is not a commit of '{}'", branches.base)));
        }
        let compared = client.compare(&repo, &base_sha, &branches.head_sha).await?;
        if compared.behind == 0 {
            return Ok(json!({"status": "up_to_date", "head_sha": branches.head_sha}));
        }
        let commits = Commits { base: compared.merge_base, ours: branches.head_sha.clone(), theirs: base_sha };
        // GitHub would refuse the merge at the end, after all the work.
        if !self.0.can_change_workflows() && brings_workflows(&client, &repo, &commits).await? == Some(true) {
            return Err(self.refuse_workflows(&client, &repo, &commits).await?);
        }
        let merged = match tree::merge(&client, &repo, &commits, &resolutions).await? {
            Merge::Clean(merged) => merged,
            Merge::Conflicts(conflicts) => {
                return Ok(json!({
                    "status": "conflict", "head_sha": commits.ours, "base_sha": commits.theirs,
                    "merge_base_sha": commits.base, "reason": explain(&conflicts), "conflicts": conflicts,
                }));
            }
        };
        if !writes {
            return Ok(json!({
                "status": "ready", "head_sha": commits.ours, "base_sha": commits.theirs,
                "merge_base_sha": commits.base, "conflicts": [],
                "reason": "nothing needs a decision: call the tool again with head_sha and base_sha to commit the merge",
            }));
        }
        match write(&client, &repo, &branches, &commits, &merged, &branches.message()).await {
            Ok(commit) => Ok(json!({"status": "merged", "head_sha": commit})),
            Err(error) if is_forbidden(&error) => Err(Error::Forbidden(no_permission(&error))),
            Err(error) => Err(error.into()),
        }
    }

    /// What the agent can do instead, by what is in conflict.
    async fn refuse_workflows(&self, client: &Installation, repo: &Repo, commits: &Commits) -> Result<Error> {
        let found = match tree::merge(client, repo, commits, &Resolutions::new()).await? {
            Merge::Conflicts(found) => found,
            Merge::Clean(_) => Vec::new(),
        };
        let (workflows, others): (Vec<_>, Vec<_>) = found.into_iter().partition(|c| is_workflow(&c.path));
        let changed = "the base branch changed files in .github/workflows, which this merge would bring along";
        Ok(Error::Forbidden(if !others.is_empty() {
            format!(
                "{changed}, and agents may not push those. A person has to merge the base branch: {}",
                explain(&others)
            )
        } else if workflows.is_empty() {
            format!("{changed}, and agents may not push those. Nothing is in conflict: leave the merge to carrier")
        } else {
            format!("{}. {changed}: {PROPOSE}", explain(&workflows))
        }))
    }
}

fn has_markers(content: &str) -> bool {
    content.lines().any(|line| line.starts_with("<<<<<<< ")) && content.lines().any(|line| line.starts_with(">>>>>>> "))
}

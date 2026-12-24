//! `merge_base_branch`: how an agent finishes a merge that carrier could not
//! decide.
//!
//! GitHub's own tools only make commits with one parent, which leaves the pull
//! request in conflict. This tool belongs to the brokered GitHub server and
//! writes with the token the agent's grant is narrowed to.

use std::sync::LazyLock;

use carrier_core::{json, Error, Object, Result, Value};
use serde::Deserialize;

use super::tree::{self, Commits, Merge, Resolution, Resolutions};
use super::{explain, is_forbidden, no_permission, write, Branches};
use crate::github::api::Repo;
use crate::github::pull_guard::{state_of, PullState};
use crate::github::{GitHub, Permissions};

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

/// The tool for agents with a grant for `repositories` and `permissions`.
pub(crate) struct ResolveTool<'a> {
    pub github: &'a GitHub,
    pub repositories: &'a [String],
    pub permissions: &'a Permissions,
}

impl ResolveTool<'_> {
    pub const NAME: &'static str = "merge_base_branch";

    /// Whether a grant with these limits may use the tool. No repositories
    /// means all of the installation, which is too much for writing; no
    /// permissions means a token without limits.
    pub fn usable(repositories: &[String], permissions: &Permissions) -> bool {
        let contents = permissions.get("contents").is_some_and(|level| level == "write");
        !repositories.is_empty() && (permissions.is_empty() || contents)
    }

    /// The tool as `tools/list` shows it.
    pub fn description() -> Value {
        DESCRIPTION.clone()
    }

    /// The answer, or what the agent must do differently.
    pub async fn call(&self, arguments: Object) -> Result<Value> {
        let arguments: Arguments = serde_json::from_value(arguments.into())
            .map_err(|error| Error::Invalid(format!("{}: {error}", Self::NAME)))?;
        let repo = Repo::parse(&format!("{}/{}", arguments.owner, arguments.repo))?;
        if !self.repositories.iter().any(|listed| listed.eq_ignore_ascii_case(repo.as_str())) {
            return Err(Error::Forbidden(format!("{} is not one of this step's github_repositories", repo.as_str())));
        }
        if !Self::usable(self.repositories, self.permissions) {
            return Err(Error::Forbidden("this agent may not write to the repository (contents: write)".into()));
        }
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

        let client = self.github.narrowed(self.repositories, self.permissions).await?;
        let number = arguments.pull_number;
        let pr = client.pull(&repo, number).await?;
        if let PullState::Over(reason) = state_of(&pr, &repo, number) {
            return Err(Error::Conflict(reason));
        }
        let branches = Branches::of(&client, &repo, &pr).await?.map_err(Error::Forbidden)?;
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
        match write(&client, &repo, &branches, &commits, merged, &branches.message()).await {
            Ok(commit) => Ok(json!({"status": "merged", "head_sha": commit})),
            Err(error) if is_forbidden(&error) => Err(Error::Forbidden(no_permission(&error))),
            Err(error) => Err(error.into()),
        }
    }
}

fn has_markers(content: &str) -> bool {
    content.lines().any(|line| line.starts_with("<<<<<<< ")) && content.lines().any(|line| line.starts_with(">>>>>>> "))
}

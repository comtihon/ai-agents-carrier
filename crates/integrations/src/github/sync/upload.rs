//! `upload_files`: how an agent commits files that are too large to be tool
//! arguments, such as a lock file.
//!
//! The tool call names the files and is checked here. Their contents follow in
//! a request from the agent's shell (`mcp/broker/uploads.rs`), and become one
//! commit on the head the agent worked on.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use carrier_core::{json, Error, Object, Result, Value};
use serde::{Deserialize, Serialize};

use super::change::is_workflow;
use super::git::FILE;
use super::tree::files_that_are_directories;
use super::{is_forbidden, AgentAccess, PROPOSE};
use crate::github::api::{Installation, Repo};
use crate::shared::http::ApiError;

const MAX_FILES: usize = 100;
const MAX_PATH: usize = 1000;
const MAX_MESSAGE: usize = 10_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Named {
    path: String,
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
    head_sha: String,
    message: String,
    files: Vec<Named>,
}

static DESCRIPTION: LazyLock<Value> = LazyLock::new(|| {
    let text = |what: &str| json!({"type": "string", "description": what});
    json!({
        "name": UploadTool::NAME,
        "description": "Commit files from your checkout to a pull request's branch without passing their contents as \
            arguments. Use it for large or generated files such as lock files. Name the files here; the answer is a \
            shell command that sends them. Run it once, within ten minutes, in the root of your checkout: it makes \
            one commit with all the files, byte for byte, and prints the new head_sha. Files keep their mode, new \
            ones are not executable. Files in .github/workflows are refused; the base branch's changes of them come \
            with merge_base_branch. This does not finish a merge: for large files in conflict use merge_base_branch \
            with upload: true.",
        "inputSchema": {
            "type": "object",
            "required": ["owner", "repo", "pullNumber", "head_sha", "message", "files"],
            "additionalProperties": false,
            "properties": {
                "owner": text("Repository owner"),
                "repo": text("Repository name"),
                "pullNumber": {"type": "integer", "description": "Pull request number"},
                "head_sha": text("Full id of the branch's head commit that your files are based on"),
                "message": text("Commit message"),
                "files": {
                    "type": "array",
                    "description": "Every file of the commit",
                    "minItems": 1,
                    "maxItems": MAX_FILES,
                    "items": {
                        "type": "object",
                        "required": ["path"],
                        "additionalProperties": false,
                        "properties": {
                            "path": text("Path in the repository"),
                            "delete": {"type": "boolean", "description": "Delete the file instead"},
                        },
                    },
                },
            },
        },
    })
});

/// A file of a [`Plan`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Planned {
    path: String,
    mode: String,
    delete: bool,
}

/// A commit that was checked and lacks only the contents.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Plan {
    repo: String,
    pull_number: u64,
    head_sha: String,
    /// The tree of `head_sha`.
    tree: String,
    message: String,
    files: Vec<Planned>,
}

impl Plan {
    /// Name of each part to send, and the path it is the content of.
    pub fn parts(&self) -> impl Iterator<Item = (String, &str)> {
        let named = self.files.iter().enumerate().filter(|(_, file)| !file.delete);
        named.map(|(at, file)| (format!("file{at}"), file.path.as_str()))
    }
}

/// A commit no branch has yet.
pub(crate) struct Ready {
    client: Installation,
    repo: Repo,
    branch: String,
    head_sha: String,
    /// `None`: the files are what the head has already.
    commit: Option<String>,
}

/// The tool for agents with this access.
pub(crate) struct UploadTool<'a>(pub AgentAccess<'a>);

impl UploadTool<'_> {
    pub const NAME: &'static str = "upload_files";

    /// The tool as `tools/list` shows it.
    pub fn description() -> Value {
        DESCRIPTION.clone()
    }

    /// Check a call. Nothing is written.
    pub async fn plan(&self, arguments: Object) -> Result<Plan> {
        let arguments: Arguments = serde_json::from_value(arguments.into())
            .map_err(|error| Error::Invalid(format!("{}: {error}", Self::NAME)))?;
        let repo = self.0.repo(&format!("{}/{}", arguments.owner, arguments.repo))?;
        if arguments.message.trim().is_empty() || arguments.message.len() > MAX_MESSAGE {
            return Err(Error::Invalid(format!("message must have 1 to {MAX_MESSAGE} bytes")));
        }
        if arguments.files.is_empty() || arguments.files.len() > MAX_FILES {
            return Err(Error::Invalid(format!("name 1 to {MAX_FILES} files")));
        }
        let mut seen = BTreeSet::new();
        for file in &arguments.files {
            check_path(&file.path)?;
            if !seen.insert(&file.path) {
                return Err(Error::Invalid(format!("{} is named twice", file.path)));
            }
        }

        let (client, branches) = self.0.branches(&repo, arguments.pull_number).await?;
        if arguments.head_sha != branches.head_sha {
            return Err(moved(&branches.head_sha));
        }
        let Some((tree, present)) = client.tree(&repo, &branches.head_sha).await? else {
            return Err(Error::Invalid("the repository has more files than GitHub lists in one answer".into()));
        };
        let mut files = Vec::new();
        for Named { path, delete } in arguments.files {
            let mode = match present.get(&path) {
                Some(entry) if !entry.is_file() => {
                    return Err(Error::Invalid(format!("{path} is a symlink or submodule, which stays as it is")));
                }
                Some(entry) => entry.mode.clone(),
                None if delete => {
                    return Err(Error::Invalid(format!("{path} does not exist in {}", branches.head_sha)))
                }
                None => FILE.to_owned(),
            };
            files.push(Planned { path, mode, delete });
        }
        let gone: BTreeSet<&str> = files.iter().filter(|file| file.delete).map(|file| file.path.as_str()).collect();
        let after = present.keys().chain(files.iter().map(|file| &file.path)).map(String::as_str);
        let after = after.filter(|path| !gone.contains(path)).collect();
        if let Some(path) = files_that_are_directories(&after).first() {
            let why = format!("{path} cannot be a file or symlink and a directory at once");
            return Err(Error::Invalid(why));
        }
        let (repo, message) = (repo.as_str().to_owned(), arguments.message);
        Ok(Plan { repo, pull_number: arguments.pull_number, head_sha: branches.head_sha, tree, message, files })
    }

    /// Create the commit from the parts [`Plan::parts`] names. No branch moves.
    pub async fn commit(&self, plan: &Plan, parts: BTreeMap<String, Vec<u8>>) -> Result<Ready> {
        let contents = by_path(plan.parts(), parts)?;
        let repo = self.0.repo(&plan.repo)?;
        let (client, branches) = self.0.branches(&repo, plan.pull_number).await?;
        if plan.head_sha != branches.head_sha {
            return Err(moved(&branches.head_sha));
        }
        let mut blobs = BTreeMap::new();
        for (path, content) in contents {
            blobs.insert(path, client.create_blob(&repo, &content).await.map_err(refused)?);
        }
        let entry = |file: &Planned| {
            let sha = blobs.get(file.path.as_str());
            json!({"path": file.path, "mode": file.mode, "type": "blob", "sha": sha})
        };
        let tree = client.create_tree(&repo, &plan.tree, plan.files.iter().map(entry).collect());
        let tree = tree.await.map_err(refused)?;
        let commit = if tree == plan.tree {
            None
        } else {
            Some(client.create_commit(&repo, &plan.message, &tree, &[&plan.head_sha]).await.map_err(refused)?)
        };
        Ok(Ready { client, repo, branch: branches.head, head_sha: branches.head_sha, commit })
    }
}

impl Ready {
    /// Move the branch to the commit, if nobody else moved it.
    pub async fn publish(self) -> Result<Value> {
        let Self { client, repo, branch, head_sha, commit } = self;
        let Some(commit) = commit else {
            return Ok(json!({"status": "unchanged", "head_sha": head_sha}));
        };
        // GitHub would also accept the commit for a branch that was set back.
        let now = client.branch_sha(&repo, &branch).await?;
        if now != head_sha {
            return Err(moved(&now));
        }
        client.move_branch(&repo, &branch, &commit).await.map_err(|error| match error.status {
            Some(409 | 422) => Error::Conflict(format!(
                "{error}. If the branch moved, bring your checkout up to date and call {} again",
                UploadTool::NAME
            )),
            _ => refused(error),
        })?;
        tracing::info!(repo = repo.as_str(), branch, commit, "GitHub: committed files an agent uploaded");
        Ok(json!({"status": "committed", "head_sha": commit}))
    }
}

fn moved(now: &str) -> Error {
    let tool = UploadTool::NAME;
    Error::Conflict(format!("the branch is at {now} now: bring your checkout up to date and call {tool} again"))
}

/// The contents of exactly the files that were announced, in that order.
pub(super) fn by_path<'a>(
    announced: impl Iterator<Item = (String, &'a str)>,
    mut parts: BTreeMap<String, Vec<u8>>,
) -> Result<Vec<(&'a str, Vec<u8>)>> {
    let (mut found, mut missing) = (Vec::new(), Vec::new());
    for (name, path) in announced {
        match parts.remove(&name) {
            Some(content) => found.push((path, content)),
            None => missing.push(path),
        }
    }
    if !missing.is_empty() {
        return Err(Error::Invalid(format!("the upload lacks {}", missing.join(", "))));
    }
    if !parts.is_empty() {
        return Err(Error::Invalid("the upload has files that were not named in the tool call".into()));
    }
    Ok(found)
}

pub(super) fn refused(error: ApiError) -> Error {
    if is_forbidden(&error) {
        return Error::Forbidden(format!("{error}. The GitHub App needs the permission Contents: write"));
    }
    error.into()
}

/// A path that means the same file to `curl` in a checkout.
pub(super) fn check_plain(path: &str) -> Result<()> {
    let part = |part: &str| !matches!(part, "" | "." | "..") && !part.eq_ignore_ascii_case(".git");
    let drive = path.as_bytes().get(1) == Some(&b':');
    let odd = path.contains('\\') || path.chars().any(char::is_control);
    if path.len() > MAX_PATH || drive || odd || !path.split('/').all(part) {
        return Err(Error::Invalid(format!("{path:?} is not a plain path relative to the repository's root")));
    }
    Ok(())
}

fn check_path(path: &str) -> Result<()> {
    check_plain(path)?;
    if is_workflow(path) {
        let merge = super::ResolveTool::NAME;
        return Err(Error::Forbidden(format!(
            "{path}: {PROPOSE}. What else only the base branch changed is not yours to report: {merge} brings it \
             along"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_paths_outside_the_workflows_are_accepted() {
        for path in
            ["package-lock.json", "a b/ü.bin", ".github/dependabot.yml", ".github/workflows-old/x", ".gitignore"]
        {
            assert_eq!(check_path(path), Ok(()), "{path}");
        }
        let long = "a".repeat(MAX_PATH + 1);
        for path in
            ["", "/etc/passwd", "../x", "a/../b", "a/./b", "a//b", "a/", ".git/config", "sub/.GIT/hooks/x", "a\\b"]
                .into_iter()
                .chain(["C:/x", "a\nb", &long])
        {
            assert!(matches!(check_path(path), Err(Error::Invalid(_))), "{path}");
        }
        for path in [".github/workflows/ci.yml", ".GitHub/Workflows/ci.yml", ".github/workflows"] {
            assert!(matches!(check_path(path), Err(Error::Forbidden(_))), "{path}");
        }
    }
}

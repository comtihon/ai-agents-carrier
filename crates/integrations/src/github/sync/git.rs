//! Commits, trees and branches through GitHub's Git Data API.

use std::collections::BTreeMap;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::{json, Error, Value};
use reqwest::Method;

use crate::github::api::{encoded, Installation, Repo};
use crate::github::policy::is_protected;
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

/// A regular file.
pub(super) const FILE: &str = "100644";
/// A regular file with the executable bit.
const EXECUTABLE: &str = "100755";

/// Rules of a branch GitHub lists at once, its maximum.
const RULES: usize = 100;

/// What a tree has at a path: a file, a symlink or a submodule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::github) struct Entry {
    pub mode: String,
    /// `blob`, or `commit` for a submodule.
    pub kind: String,
    pub sha: String,
}

impl Entry {
    /// Not a symlink or a submodule.
    pub fn is_file(&self) -> bool {
        self.kind == "blob" && matches!(self.mode.as_str(), FILE | EXECUTABLE)
    }
}

/// Path → entry; directories are left out.
pub(in crate::github) type Tree = BTreeMap<String, Entry>;

/// How a branch relates to the commit it should contain.
pub(in crate::github) struct Comparison {
    /// Commits it lacks.
    pub behind: u64,
    pub merge_base: String,
}

/// `branch` as part of a path.
fn branch_path(branch: &str) -> String {
    branch.split('/').map(encoded).collect::<Vec<_>>().join("/")
}

impl Installation {
    /// What `head` lacks of `base`, both commits.
    pub(in crate::github) async fn compare(&self, repo: &Repo, base: &str, head: &str) -> ApiResult<Comparison> {
        // One commit per page: only the counts matter.
        let range = format!("{}...{}", encoded(base), encoded(head));
        let path = format!("/repos/{}/compare/{range}?per_page=1", repo.as_str());
        let answer = self.get(&path, "comparing the branches").await?;
        let behind = answer["behind_by"].as_u64();
        let behind =
            behind.ok_or_else(|| Error::Upstream("GitHub's comparison says nothing about behind_by".into()))?;
        Ok(Comparison { behind, merge_base: text(&answer["merge_base_commit"]["sha"]) })
    }

    /// The branch pull requests go into unless somebody says otherwise.
    pub(in crate::github) async fn default_branch(&self, repo: &Repo) -> ApiResult<String> {
        let view = self.get(&format!("/repos/{}", repo.as_str()), "reading the repository").await?;
        let name = text(&view["default_branch"]);
        if name.is_empty() {
            return Err(Error::Upstream("GitHub names no default branch".into()).into());
        }
        Ok(name)
    }

    /// Whether nobody but people and their own workflows write to the branch:
    /// it is the default branch, `main`, `master`, or rules protect it. A rule
    /// that only forbids force pushes does not count: carrier never forces.
    pub(in crate::github) async fn is_branch_protected(&self, repo: &Repo, branch: &str) -> ApiResult<bool> {
        if is_protected(branch) || self.default_branch(repo).await?.eq_ignore_ascii_case(branch) {
            return Ok(true);
        }
        let path = format!("/repos/{}/branches/{}", repo.as_str(), branch_path(branch));
        let view = self.get(&path, "reading the branch").await?;
        if view["protected"] == false {
            return Ok(false);
        }
        // GitHub sets `protected` for any active rule, and `protection.enabled`
        // for classic branch protection.
        Ok(view["protection"]["enabled"] != false || !self.only_force_is_forbidden(repo, branch).await?)
    }

    /// Whether the rulesets of the branch say nothing but "no force pushes".
    /// When GitHub names no rule, somebody else has to say why it is protected.
    async fn only_force_is_forbidden(&self, repo: &Repo, branch: &str) -> ApiResult<bool> {
        let path = format!("/repos/{}/rules/branches/{}?per_page={RULES}", repo.as_str(), branch_path(branch));
        let answer = match self.get(&path, "reading the rules of the branch").await {
            // Not to be taken for a branch that is not there.
            Err(error) if error.is(404) => return Ok(false),
            answer => answer?,
        };
        let rules = items(&answer);
        // A full page may not be all of them.
        Ok(!rules.is_empty() && rules.len() < RULES && rules.iter().all(|rule| rule["type"] == "non_fast_forward"))
    }

    /// Let GitHub merge the base branch into the pull request's, if its head
    /// still is `head`. GitHub does it later.
    pub(super) async fn update_branch(&self, repo: &Repo, number: u64, head: &str) -> ApiResult<()> {
        let path = format!("/repos/{}/pulls/{number}/update-branch", repo.as_str());
        let body = json!({"expected_head_sha": head});
        self.call(Method::PUT, &path, "updating the branch", Some(body)).await.map(drop)
    }

    /// Merge the commit `from` into `branch`, unless they conflict.
    pub(in crate::github) async fn merge_into(
        &self,
        repo: &Repo,
        branch: &str,
        from: &str,
        message: &str,
    ) -> ApiResult<()> {
        let path = format!("/repos/{}/merges", repo.as_str());
        let body = json!({"base": branch, "head": from, "commit_message": message});
        self.call(Method::POST, &path, "merging the base branch", Some(body)).await.map(drop)
    }

    /// Equal for commits with the same files.
    pub(in crate::github) async fn tree_id(&self, repo: &Repo, commit: &str) -> ApiResult<String> {
        let path = format!("/repos/{}/git/commits/{}", repo.as_str(), encoded(commit));
        let id = self.get(&path, "reading the commit").await?["tree"]["sha"].as_str().map(str::to_owned);
        id.ok_or_else(|| Error::Upstream("GitHub's answer names no files".into()).into())
    }

    /// Every file of a commit and the id of its tree; `None` when GitHub
    /// lists only a part.
    pub(in crate::github) async fn tree(&self, repo: &Repo, commit: &str) -> ApiResult<Option<(String, Tree)>> {
        let id = self.tree_id(repo, commit).await?;
        Ok(self.files_of(repo, &id).await?.map(|files| (id, files)))
    }

    /// Every file of a tree; `None` when GitHub lists only a part.
    pub(super) async fn files_of(&self, repo: &Repo, tree: &str) -> ApiResult<Option<Tree>> {
        let path = format!("/repos/{}/git/trees/{}?recursive=1", repo.as_str(), encoded(tree));
        let answer = self.get(&path, "listing the files").await?;
        if answer["truncated"] != false {
            return Ok(None);
        }
        let entries = items(&answer["tree"]).iter().filter(|entry| entry["type"] != "tree").map(|entry| {
            let [mode, kind, sha] = ["mode", "type", "sha"].map(|key| text(&entry[key]));
            (text(&entry["path"]), Entry { mode, kind, sha })
        });
        Ok(Some(entries.collect()))
    }

    /// The text of a file; `None` when it is not UTF-8.
    pub(in crate::github) async fn file_text(&self, repo: &Repo, blob: &str) -> ApiResult<Option<String>> {
        let path = format!("/repos/{}/git/blobs/{}", repo.as_str(), encoded(blob));
        let answer = self.get(&path, "reading a file").await?;
        let packed: String = text(&answer["content"]).split_ascii_whitespace().collect();
        if answer["encoding"] != "base64" {
            return Ok(None);
        }
        Ok(STANDARD.decode(packed).ok().and_then(|bytes| String::from_utf8(bytes).ok()))
    }

    /// Store the content of a file; its id.
    pub(super) async fn create_blob(&self, repo: &Repo, content: &[u8]) -> ApiResult<String> {
        let body = json!({"encoding": "base64", "content": STANDARD.encode(content)});
        let path = format!("/repos/{}/git/blobs", repo.as_str());
        created(&self.call(Method::POST, &path, "storing a file", Some(body)).await?)
    }

    /// `base` with `changes`; the id of the new tree.
    pub(in crate::github) async fn create_tree(
        &self,
        repo: &Repo,
        base: &str,
        changes: Vec<Value>,
    ) -> ApiResult<String> {
        let body = json!({"base_tree": base, "tree": changes});
        let path = format!("/repos/{}/git/trees", repo.as_str());
        created(&self.call(Method::POST, &path, "creating the files", Some(body)).await?)
    }

    pub(in crate::github) async fn create_commit(
        &self,
        repo: &Repo,
        message: &str,
        tree: &str,
        parents: &[&str],
    ) -> ApiResult<String> {
        let body = json!({"message": message, "tree": tree, "parents": parents});
        let path = format!("/repos/{}/git/commits", repo.as_str());
        created(&self.call(Method::POST, &path, "creating the commit", Some(body)).await?)
    }

    /// Move a branch forward. GitHub refuses when `commit` does not contain
    /// what the branch has.
    pub(in crate::github) async fn move_branch(&self, repo: &Repo, branch: &str, commit: &str) -> ApiResult<()> {
        let path = format!("/repos/{}/git/refs/heads/{}", repo.as_str(), branch_path(branch));
        let body = json!({"sha": commit, "force": false});
        self.call(Method::PATCH, &path, "moving the branch", Some(body)).await.map(drop)
    }
}

fn created(answer: &Value) -> ApiResult<String> {
    let sha = text(&answer["sha"]);
    if sha.is_empty() {
        return Err(Error::Upstream("GitHub's answer names no object".into()).into());
    }
    Ok(sha)
}

//! What a branch of a fork gets from upstream, and how it gets there.
//!
//! Files Actions run come only when they passed (`forks/gate.rs`). Any other
//! stays as the fork has it, and from then on it is like one the fork changed
//! itself: once the update is merged, upstream's version is in the last common
//! commit, and the fork differs from that.

use std::collections::BTreeMap;

use carrier_core::{json, Error, Value};
use carrier_net::jws::sha256;

use super::change::Incoming;
use super::git::{Entry, Tree, FILE};
use super::settled::Settled;
use super::sides::commit_checked;
use super::tree::{self, Commits, Merge, Resolution};
use super::{explain, Writers};
use crate::github::api::{Installation, Repo};
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};
use crate::shared::signature::hex;

/// What `theirs` of `commits`, a commit of upstream, would change in `ours`.
pub(in crate::github) struct News {
    commits: Commits,
    /// Files that stay as `ours` has them are decided.
    merge: Settled,
    /// What Actions would run once it is pushed, and nobody passed yet.
    pub incoming: Incoming,
    left_out: BTreeMap<String, String>,
}

/// Identifies a file as a branch has it.
fn version_of(path: &str, entry: Option<&Entry>) -> String {
    let entry = entry.map(|entry| [&entry.mode, &entry.kind, &entry.sha]);
    hex(&sha256(json!([path, entry]).to_string()))
}

/// A file that `ours` changed or deleted, and `theirs` has otherwise. One that
/// only `ours` ever had is not upstream's business.
fn is_own([last, ours, theirs]: [Option<&Entry>; 3]) -> bool {
    ours != last && ours != theirs && (last.is_some() || theirs.is_some())
}

impl News {
    /// `None` when GitHub does not list all files.
    pub async fn read(client: &Installation, repo: &Repo, commits: &Commits) -> ApiResult<Option<Self>> {
        let Some(mut merge) = Settled::of(client, repo, commits).await? else { return Ok(None) };
        merge.decide(Resolution::Ours, is_own);
        let (incoming, refused) = Incoming::read(client, repo, &merge).await?;
        let mut news = Self { commits: commits.clone(), merge, incoming, left_out: BTreeMap::new() };
        for (path, why) in refused {
            news.leave_out(&path, &why);
        }
        Ok(Some(news))
    }

    /// The version of a file that stays if it is left out.
    pub fn version_here(&self, path: &str) -> String {
        version_of(path, self.merge.sides.ours.get(path))
    }

    /// The file stays as it is.
    pub fn leave_out(&mut self, path: &str, why: &str) {
        self.incoming.remove(path);
        self.merge.decided.insert(path.to_owned(), Resolution::Ours);
        self.left_out.insert(path.to_owned(), why.to_owned());
    }

    /// Nothing else will be left out: decide about files upstream deleted.
    /// What stays may use them, and a new file that is left out may be one of
    /// them under another name.
    pub fn settle(&mut self) {
        let sides = &self.merge.sides;
        if self.left_out.is_empty() && !self.merge.decided.keys().any(|path| sides.ours.contains_key(path)) {
            return;
        }
        let is_deleted = |path: &&String| {
            sides.ours.contains_key(*path) && sides.last.contains_key(*path) && !sides.theirs.contains_key(*path)
        };
        let deleted: Vec<String> = self.merge.run_files().filter(is_deleted).cloned().collect();
        for path in deleted.iter().filter(|path| !self.merge.decided.contains_key(*path)).collect::<Vec<_>>() {
            self.leave_out(path, "upstream deleted it, and files that stay here may need it");
        }
    }

    /// What is left out of this update, and why.
    pub fn left_out(&self) -> impl Iterator<Item = (&str, &str)> {
        self.left_out.iter().map(|(path, why)| (path.as_str(), why.as_str()))
    }

    /// Whether the branch becomes exactly what upstream has, if it has no
    /// commits of its own.
    pub fn is_whole(&self) -> bool {
        self.merge.decided.is_empty()
    }

    /// Create `branch` with everything upstream has, but the files that stay;
    /// its commit.
    pub async fn create(
        &self,
        (client, writers): (&Installation, &Writers<'_>),
        repo: &Repo,
        branch: &str,
    ) -> ApiResult<String> {
        let Commits { ours, theirs, .. } = &self.commits;
        // The branch gets every file of upstream, whoever changed it last.
        let whole = Commits { base: ours.clone(), ours: ours.clone(), theirs: theirs.clone() };
        let write = |writer: Installation| async move {
            let head = self.head(client, &writer, repo).await?;
            writer.create_branch(repo, branch, &head).await?;
            Ok(head)
        };
        match writers.write(client, repo, &whole, write).await {
            // An earlier pass came as far as this.
            Err(error) if error.is(422) => match client.branch_sha(repo, branch).await {
                Ok(head) if self.is_head(client, repo, &head).await? => Ok(head),
                Ok(_) => {
                    let why = format!("the branch {branch} has other commits than carrier would put there; delete it");
                    Err(Error::Conflict(why).into())
                }
                Err(_) => Err(error),
            },
            other => other,
        }
    }

    /// Upstream's files with those that stay.
    fn files(&self) -> Tree {
        let mut files = self.merge.sides.theirs.clone();
        for path in self.merge.decided.keys() {
            match self.merge.sides.ours.get(path) {
                Some(entry) => drop(files.insert(path.clone(), entry.clone())),
                None => drop(files.remove(path)),
            }
        }
        files
    }

    /// Upstream's commit, or one on top of it with the files that stay. No
    /// branch has it yet.
    async fn head(&self, client: &Installation, writer: &Installation, repo: &Repo) -> ApiResult<String> {
        let theirs = &self.commits.theirs;
        if self.is_whole() {
            return Ok(theirs.clone());
        }
        let change = |path: &String| match self.merge.sides.ours.get(path) {
            Some(entry) => json!({"path": path, "mode": entry.mode, "type": entry.kind, "sha": entry.sha}),
            None => json!({"path": path, "mode": FILE, "type": "blob", "sha": null}),
        };
        let changes: Vec<Value> = self.merge.decided.keys().map(change).collect();
        let base = writer.tree_id(repo, theirs).await?;
        let tree = writer.create_tree(repo, &base, changes).await?;
        if client.files_of(repo, &tree).await? != Some(self.files()) {
            return Err(unproven("it has other files than carrier put there"));
        }
        writer.create_commit(repo, "ci: keep the fork's version of files Actions run", &tree, &[theirs]).await
    }

    /// Whether `commit` is what [`Self::head`] makes.
    async fn is_head(&self, client: &Installation, repo: &Repo, commit: &str) -> ApiResult<bool> {
        let theirs = &self.commits.theirs;
        if self.is_whole() || commit == theirs {
            return Ok(self.is_whole() && commit == theirs);
        }
        let parents = &client.commit(repo, commit).await?["parents"];
        if !matches!(items(parents), [parent] if text(&parent["sha"]) == *theirs) {
            return Ok(false);
        }
        Ok(client.tree(repo, commit).await?.is_some_and(|(_, files)| files == self.files()))
    }

    /// Bring `branch`, which is at `ours`, what upstream has, but the files
    /// that stay; its new commit. The inner error says what is in conflict;
    /// nothing was written then.
    pub async fn bring(
        &self,
        (client, writers): (&Installation, &Writers<'_>),
        repo: &Repo,
        branch: &str,
        message: &str,
    ) -> ApiResult<Result<String, String>> {
        let commits = &self.commits;
        if self.is_whole() && commits.base == commits.ours {
            let write = |writer: Installation| async move { writer.move_branch(repo, branch, &commits.theirs).await };
            writers.write(client, repo, commits, write).await?;
            return Ok(Ok(commits.theirs.clone()));
        }
        // GitHub would show its merge only when the branch has it.
        let merged = match tree::merge(client, repo, commits, &self.merge.decided).await? {
            Merge::Clean(merged) => merged,
            Merge::Conflicts(found) => return Ok(Err(explain(&found))),
        };
        let merged = &merged;
        let write = |writer: Installation| async move {
            let check = |files: &Tree| self.merge.check(files);
            commit_checked((client, &writer), repo, branch, commits, (merged, message), check).await
        };
        match writers.write(client, repo, commits, write).await? {
            Ok(commit) => Ok(Ok(commit)),
            Err(why) => Err(unproven(&why)),
        }
    }
}

fn unproven(why: &str) -> crate::shared::http::ApiError {
    Error::Conflict(format!("nothing was pushed, the tree GitHub made is not the one that was checked: {why}")).into()
}

/// A file Actions run that an update leaves as the fork has it.
pub(in crate::github) struct LeftOut {
    pub path: String,
    /// See [`News::version_here`].
    pub version: String,
    /// Whether upstream has the file no more.
    pub is_deleted: bool,
}

/// Files Actions run that upstream, `theirs` of `commits`, changed since the
/// last common commit, and `head`, which has all its commits, has otherwise.
pub(in crate::github) async fn left_out(
    client: &Installation,
    repo: &Repo,
    commits: &Commits,
    head: &str,
) -> ApiResult<Vec<LeftOut>> {
    let commits = Commits { ours: head.to_owned(), ..commits.clone() };
    let Some(merge) = Settled::of(client, repo, &commits).await? else { return Ok(Vec::new()) };
    let differs = |path: &&String| {
        let [last, ours, theirs] = merge.sides.versions(path);
        theirs != last && theirs != ours
    };
    let file = |path: &String| LeftOut {
        path: path.clone(),
        version: version_of(path, merge.sides.ours.get(path)),
        is_deleted: !merge.sides.theirs.contains_key(path),
    };
    Ok(merge.run_files().filter(differs).map(file).collect())
}

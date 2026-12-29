//! Merging two commits file by file, and committing the result.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::{json, Value};
use serde::Serialize;

use super::change::is_workflow;
use super::git::{Entry, Tree, FILE};
use super::{lock, manifest, text};
use crate::github::api::{Installation, Repo};
use crate::shared::http::ApiResult;

/// The two commits to merge and the last one they share.
#[derive(Debug, Clone)]
pub(in crate::github) struct Commits {
    pub base: String,
    pub ours: String,
    pub theirs: String,
}

/// A file that needs a decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Conflict {
    pub path: String,
    pub reason: String,
}

impl Conflict {
    /// GitHub does not list all files, so nobody can compare them.
    pub fn unlisted() -> Self {
        let reason = "the repository has more files than GitHub lists in one answer".to_owned();
        Self { path: String::new(), reason }
    }
}

/// What a file becomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Resolution {
    /// Only for a file in conflict.
    Content(String),
    /// The same, by the id of a blob GitHub has already.
    Stored(String),
    /// The same.
    Delete,
    /// As it is on that side, also when it is not there or only the other side
    /// changed it.
    Ours,
    Theirs,
}

/// Decisions by path.
pub(super) type Resolutions = BTreeMap<String, Resolution>;

/// A merge without open questions.
#[derive(Debug, Clone)]
pub(super) struct Merged {
    /// Tree of `theirs`, which `changes` are relative to.
    base_tree: String,
    changes: Vec<Value>,
    /// Files whose content was put together from both sides.
    pub combined: Vec<String>,
}

impl Merged {
    /// The tree as it is.
    pub fn unchanged(tree: String) -> Self {
        Self { base_tree: tree, changes: Vec::new(), combined: Vec::new() }
    }

    /// Give a file this content, whatever it had.
    pub fn set(&mut self, path: &str, mode: &str, content: &str) {
        self.changes.retain(|change| change["path"] != path);
        self.changes.push(json!({"path": path, "mode": mode, "type": "blob", "content": content}));
    }

    /// Store the files; the id of the tree.
    pub async fn create(&self, client: &Installation, repo: &Repo) -> ApiResult<String> {
        if self.changes.is_empty() {
            return Ok(self.base_tree.clone());
        }
        client.create_tree(repo, &self.base_tree, self.changes.clone()).await
    }
}

/// The outcome of looking at two commits.
#[derive(Debug)]
pub(super) enum Merge {
    Clean(Merged),
    Conflicts(Vec<Conflict>),
}

impl Merge {
    /// The error is what is in conflict.
    pub fn into_result(self) -> Result<Merged, Vec<Conflict>> {
        match self {
            Self::Clean(merged) => Ok(merged),
            Self::Conflicts(found) => Err(found),
        }
    }
}

enum File {
    Same(Option<Entry>),
    Text { mode: String, content: String },
}

/// Merge `commits`, with `resolutions` for the files that conflict. Nothing is
/// written. As with git without rename detection, a file one side moved and
/// the other changed is a conflict.
pub(super) async fn merge(
    client: &Installation,
    repo: &Repo,
    commits: &Commits,
    resolutions: &Resolutions,
) -> ApiResult<Merge> {
    let (base, ours, theirs) = tokio::try_join!(
        client.tree(repo, &commits.base),
        client.tree(repo, &commits.ours),
        client.tree(repo, &commits.theirs)
    )?;
    let (Some((_, base)), Some((_, ours)), Some((base_tree, theirs))) = (base, ours, theirs) else {
        return Ok(Merge::Conflicts(vec![Conflict::unlisted()]));
    };
    let paths: BTreeSet<&String> = ours.keys().chain(theirs.keys()).collect();
    let mut merged = Merged { base_tree, changes: Vec::new(), combined: Vec::new() };
    let (mut conflicts, mut present) = (Vec::new(), BTreeSet::new());
    for path in paths {
        let sides = [&base, &ours, &theirs].map(|tree: &Tree| tree.get(path));
        let file = match decide(client, repo, path, sides, resolutions.get(path)).await? {
            Ok(file) => file,
            Err(reason) => {
                conflicts.push(Conflict { path: path.clone(), reason });
                continue;
            }
        };
        if !matches!(file, File::Same(None)) {
            present.insert(path.as_str());
        }
        match file {
            File::Same(entry) if entry.as_ref() == sides[2] => {}
            File::Same(Some(Entry { mode, kind, sha })) => {
                merged.changes.push(json!({"path": path, "mode": mode, "type": kind, "sha": sha}));
            }
            File::Same(None) => {
                merged.changes.push(json!({"path": path, "mode": FILE, "type": "blob", "sha": null}));
            }
            File::Text { mode, content } => {
                merged.combined.push(path.clone());
                merged.changes.push(json!({"path": path, "mode": mode, "type": "blob", "content": content}));
            }
        }
    }
    let both = |path| Conflict { path, reason: "it is a file on one side and a directory on the other".into() };
    conflicts.extend(files_that_are_directories(&present).into_iter().map(both));
    let is_content = |resolution: &Resolution| !matches!(resolution, Resolution::Ours | Resolution::Theirs);
    let given = resolutions.iter().filter(|(_, resolution)| is_content(resolution)).map(|(path, _)| path);
    let unknown = given.filter(|path| !both_changed(path, &base, &ours, &theirs));
    conflicts.extend(unknown.map(|path| Conflict { path: path.clone(), reason: "it is not in conflict".into() }));
    Ok(if conflicts.is_empty() { Merge::Clean(merged) } else { Merge::Conflicts(conflicts) })
}

fn both_changed(path: &str, base: &Tree, ours: &Tree, theirs: &Tree) -> bool {
    let [base, ours, theirs] = [base, ours, theirs].map(|tree| tree.get(path));
    ours != theirs && ours != base && theirs != base
}

/// Files among `present` that others are below: two changes that do not fit
/// together can make a path both.
pub(super) fn files_that_are_directories(present: &BTreeSet<&str>) -> Vec<String> {
    let is_file = |path: &str| {
        let mut above = path;
        while let Some((parent, _)) = above.rsplit_once('/') {
            if present.contains(parent) {
                return Some(parent.to_owned());
            }
            above = parent;
        }
        None
    };
    let found: BTreeSet<String> = present.iter().filter_map(|path| is_file(path)).collect();
    found.into_iter().collect()
}

/// What a path becomes; the inner error says why it is in conflict.
async fn decide(
    client: &Installation,
    repo: &Repo,
    path: &str,
    [base, ours, theirs]: [Option<&Entry>; 3],
    resolution: Option<&Resolution>,
) -> ApiResult<Result<File, String>> {
    match resolution {
        Some(Resolution::Ours) => return Ok(Ok(File::Same(ours.cloned()))),
        Some(Resolution::Theirs) => return Ok(Ok(File::Same(theirs.cloned()))),
        _ => {}
    }
    if ours == theirs || theirs == base {
        return Ok(Ok(File::Same(ours.cloned())));
    }
    if ours == base {
        return Ok(Ok(File::Same(theirs.cloned())));
    }
    let plain = [ours, theirs].into_iter().flatten().all(Entry::is_file);
    if !plain {
        return Ok(Err("a symlink or submodule changed on both sides".into()));
    }
    match resolution {
        Some(Resolution::Delete) => return Ok(Ok(File::Same(None))),
        Some(Resolution::Content(content)) => {
            let mode = ours.or(theirs).map_or(FILE, |entry| &entry.mode).to_owned();
            return Ok(Ok(File::Text { mode, content: content.clone() }));
        }
        Some(Resolution::Stored(sha)) => {
            let mode = ours.or(theirs).map_or(FILE, |entry| &entry.mode).to_owned();
            return Ok(Ok(File::Same(Some(Entry { mode, kind: "blob".into(), sha: sha.clone() }))));
        }
        _ => {}
    }
    let (Some(base), Some(ours), Some(theirs)) = (base, ours, theirs) else {
        let why = if base.is_none() { "both sides added it" } else { "one side deleted it, the other changed it" };
        return Ok(Err(why.into()));
    };
    if is_workflow(path) {
        // It runs as soon as it is pushed: nobody has seen a mixture.
        return Ok(Err("both sides changed the workflow".into()));
    }
    if !base.is_file() {
        return Ok(Err("it was a symlink or submodule before".into()));
    }
    let mode = if ours.mode == base.mode { &theirs.mode } else { &ours.mode }.clone();
    if ours.sha == theirs.sha || theirs.sha == base.sha {
        return Ok(Ok(File::Same(Some(Entry { mode, ..ours.clone() }))));
    }
    if ours.sha == base.sha {
        return Ok(Ok(File::Same(Some(Entry { mode, ..theirs.clone() }))));
    }
    let texts = tokio::try_join!(
        client.file_text(repo, &base.sha),
        client.file_text(repo, &ours.sha),
        client.file_text(repo, &theirs.sha)
    )?;
    let (Some(base), Some(ours), Some(theirs)) = texts else {
        return Ok(Err("a binary file changed on both sides".into()));
    };
    Ok(content(path, [&base, &ours, &theirs]).map(|content| File::Text { mode, content }))
}

/// Merge the content of a file by what it is.
fn content(path: &str, texts: [&str; 3]) -> Result<String, String> {
    let name = path.rsplit('/').next().unwrap_or(path);
    if let Some(merge) = lock::merger(name) {
        return merge(texts);
    }
    if let Some(read) = manifest::reader(name) {
        return manifest::merge(read, texts);
    }
    text::merge(texts, &|_| None).ok_or_else(|| "both sides changed the same lines".into())
}

/// Commit the merge with both sides as parents; its id. No branch moves.
pub(super) async fn commit(
    client: &Installation,
    repo: &Repo,
    commits: &Commits,
    merged: &Merged,
    message: &str,
) -> ApiResult<String> {
    let tree = merged.create(client, repo).await?;
    client.create_commit(repo, message, &tree, &[&commits.ours, &commits.theirs]).await
}

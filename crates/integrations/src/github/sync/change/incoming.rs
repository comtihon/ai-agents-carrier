//! What a commit of somebody else would let GitHub Actions run.
//!
//! Files that Actions take from the repository itself run as soon as they are
//! pushed, with the repository's secrets. So they are held against the same
//! rules as a change an agent proposes, before anything is pushed.

use std::collections::BTreeSet;

use carrier_core::{json, Value};
use carrier_net::jws::sha256;

use super::{diff_of, has_new_pins, is_workflow, pins, violations, File, Files, Kind, MAX_DIFF};
use crate::github::api::{Installation, Repo};
use crate::github::sync::git::{Entry, Tree};
use crate::shared::http::ApiResult;
use crate::shared::signature::hex;

const ACTIONS: &str = ".github/actions";
/// A local action can be anywhere; its directory has one of these.
const ACTION_FILES: [&str; 2] = ["action.yml", "action.yaml"];

/// Files that would run, and what the rules say about them.
#[derive(Debug, Clone)]
pub(in crate::github) struct Incoming {
    pub files: Vec<String>,
    /// Identifies the files and what changes in them, not the commit.
    pub digest: String,
    /// Complete, or empty.
    pub diff: String,
    /// Why the rules do not let it pass.
    pub refused: Option<String>,
}

/// Directories with a local action, but not the root: that would be all files.
fn action_directories(tree: &Tree) -> BTreeSet<String> {
    let directory = |path: &String| {
        let (directory, name) = path.rsplit_once('/')?;
        ACTION_FILES.contains(&name.to_ascii_lowercase().as_str()).then(|| directory.to_ascii_lowercase() + "/")
    };
    tree.keys().filter_map(directory).collect()
}

/// Whether Actions run the file, or find what they run through it.
fn is_run(path: &str, actions: &BTreeSet<String>) -> bool {
    let lower = path.to_ascii_lowercase();
    is_workflow(path)
        // The last two are links or submodules in place of the directories.
        || lower.starts_with(&format!("{ACTIONS}/"))
        || [ACTIONS, ".github"].contains(&lower.as_str())
        || ACTION_FILES.contains(&lower.as_str())
        || actions.iter().any(|directory| lower.starts_with(directory))
}

impl Incoming {
    /// What `theirs` changed since `last`, `ours` does not have like that and
    /// `is_kept` does not name. `None`: nothing. A file that is removed runs no
    /// more, so nobody has to look at it.
    pub async fn read(
        client: &Installation,
        repo: &Repo,
        [last, ours, theirs]: [&Tree; 3],
        is_kept: impl Fn(&str) -> bool,
    ) -> ApiResult<Option<Self>> {
        let actions = action_directories(theirs);
        let changed: Vec<(&String, Option<&Entry>, &Entry)> = theirs
            .iter()
            .filter(|(path, entry)| is_run(path, &actions) && !is_kept(path) && ours.get(*path) != Some(*entry))
            .map(|(path, entry)| (path, last.get(path), entry))
            .filter(|(_, before, entry)| *before != Some(*entry))
            .collect();
        if changed.is_empty() {
            return Ok(None);
        }
        let id = |entry: &Entry| json!([entry.mode, entry.kind, entry.sha]);
        let ids: Vec<Value> = changed.iter().map(|(path, old, new)| json!([path, old.map(id), id(new)])).collect();
        let (mut files, mut refusals) = (Files::new(), Vec::new());
        for (path, before, after) in &changed {
            match versions(client, repo, *before, after).await? {
                Ok(file) => drop(files.insert((*path).clone(), file)),
                Err(why) => refusals.push(format!("{path}: {why}")),
            }
        }
        let mut known = BTreeSet::new();
        if has_new_pins(&files) {
            for tree in [last, ours] {
                known.extend(pins(client, repo, tree).await?);
            }
        }
        let diff = diff_of(&files);
        refusals.extend(violations(&files, &Kind::DEFAULT.into(), &known, &diff));
        Ok(Some(Self {
            files: changed.iter().map(|(path, ..)| (*path).clone()).collect(),
            digest: hex(&sha256(json!([repo.as_str().to_lowercase(), ids]).to_string())),
            // Never a part of it, which would look like all of it.
            diff: if diff.len() > MAX_DIFF { String::new() } else { diff },
            refused: (!refusals.is_empty()).then(|| refusals.join("\n")),
        }))
    }

    /// GitHub does not list all files, so what would run is not known.
    pub fn unknown(repo: &Repo, commit: &str) -> Self {
        Self {
            files: Vec::new(),
            digest: hex(&sha256(json!([repo.as_str().to_lowercase(), commit]).to_string())),
            diff: String::new(),
            refused: Some("the repository has more files than GitHub lists in one answer".into()),
        }
    }
}

/// Both versions of a file; the inner error says why nobody can compare them.
async fn versions(
    client: &Installation,
    repo: &Repo,
    before: Option<&Entry>,
    after: &Entry,
) -> ApiResult<Result<File, &'static str>> {
    if !after.is_file() {
        return Ok(Err("it is a symlink or a submodule"));
    }
    let Some(before) = before else { return Ok(Err("it is a new file")) };
    if before.mode != after.mode {
        return Ok(Err("its mode changed"));
    }
    let (old, new) = tokio::try_join!(client.file_text(repo, &before.sha), client.file_text(repo, &after.sha))?;
    let (Some(old), Some(new)) = (old, new) else { return Ok(Err("it is not a text file")) };
    Ok(Ok(File { mode: after.mode.clone(), before: old, after: new }))
}

//! What a commit of somebody else would let GitHub Actions run.
//!
//! Files that Actions take from the repository itself run as soon as they are
//! pushed, with the repository's secrets. So they are held against the same
//! rules as a change an agent proposes, before anything is pushed.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::{json, Value};
use carrier_net::jws::sha256;

use super::{diff_of, has_new_pins, is_workflow, pins, rules_broken, too_large, File, Files, Kind};
use crate::github::api::{Installation, Repo};
use crate::github::sync::git::{Entry, Tree};
use crate::github::sync::settled::Settled;
use crate::shared::http::ApiResult;
use crate::shared::signature::hex;

const ACTIONS: &str = ".github/actions";
/// A local action can be anywhere; its directory has one of these.
const ACTION_FILES: [&str; 2] = ["action.yml", "action.yaml"];

/// Tells which files Actions run, or find what they run through.
pub(in crate::github::sync) struct RunFiles {
    /// Directories with a local action, but not the root: that would be all
    /// files.
    actions: BTreeSet<String>,
}

impl RunFiles {
    /// An action of one commit may use what another one put next to it.
    pub fn of(trees: [&Tree; 3]) -> Self {
        let directory = |path: &String| {
            let (directory, name) = path.rsplit_once('/')?;
            ACTION_FILES.contains(&name.to_ascii_lowercase().as_str()).then(|| directory.to_ascii_lowercase() + "/")
        };
        Self { actions: trees.into_iter().flat_map(Tree::keys).filter_map(directory).collect() }
    }

    pub fn has(&self, path: &str) -> bool {
        let lower = path.to_ascii_lowercase();
        is_workflow(path)
            // The last two are links or submodules in place of the directories.
            || lower.starts_with(&format!("{ACTIONS}/"))
            || [ACTIONS, ".github"].contains(&lower.as_str())
            || ACTION_FILES.contains(&lower.as_str())
            || self.actions.iter().any(|directory| lower.starts_with(directory))
    }
}

/// Changes the rules allow, which somebody still has to look at.
///
/// Each file stands for itself: the rules allow only other versions of what a
/// workflow uses already, so how it calls a local action or another workflow is
/// the same before and after, whichever version of those the fork has.
pub(in crate::github) struct Incoming {
    repo: String,
    /// What changes in each file, by ids.
    ids: BTreeMap<String, Value>,
    files: Files,
}

/// What a reviewer gets.
pub(in crate::github) struct Review {
    pub files: Vec<String>,
    /// Identifies the files and what changes in them, not the commit.
    pub digest: String,
    /// Complete.
    pub diff: String,
}

impl Incoming {
    /// What `theirs` of `merge` changed since the last common commit and `ours`
    /// does not have like that, without files that are decided; and what of it
    /// the rules refuse, with the reason. A file that is removed runs no more,
    /// so nobody has to look at it.
    pub(in crate::github::sync) async fn read(
        client: &Installation,
        repo: &Repo,
        merge: &Settled,
    ) -> ApiResult<(Self, BTreeMap<String, String>)> {
        let mut incoming = Self { repo: repo.as_str().to_lowercase(), ids: BTreeMap::new(), files: Files::new() };
        let mut refused = BTreeMap::new();
        let id = |entry: &Entry| json!([entry.mode, entry.kind, entry.sha]);
        for path in merge.run_files().filter(|path| !merge.decided.contains_key(*path)) {
            let [last, ours, Some(theirs)] = merge.sides.versions(path) else { continue };
            if last == Some(theirs) || ours == Some(theirs) {
                continue;
            }
            match versions(client, repo, last, theirs).await? {
                Ok(file) => {
                    incoming.ids.insert(path.clone(), json!([path, last.map(id), id(theirs)]));
                    incoming.files.insert(path.clone(), file);
                }
                Err(why) => drop(refused.insert(path.clone(), why.to_owned())),
            }
        }
        let mut known = BTreeSet::new();
        if has_new_pins(&incoming.files) {
            for tree in [&merge.sides.last, &merge.sides.ours] {
                known.extend(pins(client, repo, tree).await?);
            }
        }
        for (path, file) in &incoming.files {
            let broken = rules_broken(path, file, &Kind::DEFAULT.into(), &known);
            if !broken.is_empty() {
                refused.insert(path.clone(), broken.join("; "));
            }
        }
        refused.keys().for_each(|path| incoming.remove(path));
        Ok((incoming, refused))
    }

    pub fn paths(&self) -> Vec<String> {
        self.files.keys().cloned().collect()
    }

    pub fn remove(&mut self, path: &str) {
        self.files.remove(path);
        self.ids.remove(path);
    }

    /// `None` when nothing is left to look at. The inner error says why nobody
    /// can review it.
    pub fn review(&self) -> Option<Result<Review, String>> {
        if self.files.is_empty() {
            return None;
        }
        let diff = diff_of(&self.files);
        if let Some(why) = too_large(&diff) {
            return Some(Err(why));
        }
        let ids: Vec<&Value> = self.ids.values().collect();
        let digest = hex(&sha256(json!([self.repo, ids]).to_string()));
        Some(Ok(Review { files: self.paths(), digest, diff }))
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
    Ok(Ok(File { mode: after.mode.clone(), before: old, after: new, only: None }))
}

//! Making the new files of a change, in memory.

use std::collections::BTreeSet;

use carrier_core::ports::glob_match;

use super::edits::{self, Change, Edit};
use super::rules::{self, Dependency, RuleSet};
use super::{is_workflow, workflows_differ, File, Files, Look, Prepared, Refusal, Status, Task};
use crate::github::pull_guard::{state_of, PullState};
use crate::github::sync::git::{Entry, Tree};
use crate::github::sync::tree::{self, Commits, Merge, Merged, Resolution, Resolutions};
use crate::github::sync::{explain, Branches};
use crate::shared::http::ApiResult;
use crate::shared::json::text;

impl Task<'_> {
    pub(super) async fn look(&self) -> ApiResult<Look> {
        let (client, repo) = (self.client, self.repo);
        let pr = client.pull(repo, self.number).await?;
        if let PullState::Over(reason) = state_of(&pr, repo, self.number) {
            return Ok(Look::Over(reason));
        }
        let head_sha = text(&pr["head"]["sha"]);
        let no = |status, reason, base_sha| {
            Ok(Look::Refused(Refusal { status, reason, head_sha: head_sha.clone(), base_sha }))
        };
        let change = match Change::of(self.change) {
            Ok(change) => change,
            Err(reason) => return no(Status::Unusable, reason, String::new()),
        };
        let outside: Vec<_> = change
            .by_path()
            .into_keys()
            .filter(|path| !self.policy.paths.iter().any(|glob| glob_match(glob, path)))
            .map(|path| format!("{path}: this step's paths do not cover the file"))
            .collect();
        if !outside.is_empty() {
            return no(Status::Refused, outside.join("\n"), String::new());
        }
        let branches = match Branches::of(client, repo, &pr).await? {
            Ok(branches) => branches,
            Err(reason) => return no(Status::Refused, reason, String::new()),
        };
        let base_sha = client.branch_sha(repo, &branches.base).await?;
        match self.prepare(&change, branches, &base_sha).await? {
            Ok(ready) => Ok(Look::Ready(Box::new(ready))),
            Err((status, reason)) => no(status, reason, base_sha),
        }
    }

    /// The new files on top of the head, or of a merge with the base branch at
    /// `base_sha`.
    async fn prepare(
        &self,
        change: &Change,
        branches: Branches,
        base_sha: &str,
    ) -> ApiResult<Result<Prepared, (Status, String)>> {
        let (client, repo) = (self.client, self.repo);
        let refused = |reason: String| Ok(Err((Status::Refused, reason)));
        let unusable = |reason: String| Ok(Err((Status::Unusable, reason)));
        let (head_sha, base_sha) = (branches.head_sha.clone(), base_sha.to_owned());
        let merge_base = client.compare(repo, &base_sha, &head_sha).await?.merge_base;
        let commits = Commits { base: merge_base, ours: head_sha.clone(), theirs: base_sha.clone() };
        let trees = tokio::try_join!(
            client.tree(repo, &commits.base),
            client.tree(repo, &commits.ours),
            client.tree(repo, &commits.theirs)
        )?;
        let (Some((_, last)), Some((head_tree, head)), Some((_, base))) = trees else {
            return refused("the repository has more files than GitHub lists in one answer".into());
        };
        let sides = [&last, &head, &base];

        let by_path = change.by_path();
        let mut files = Files::new();
        let (mut merged, parents, current) = if workflows_differ(&last, &base) {
            let conflicts = match tree::merge(client, repo, &commits, &Resolutions::new()).await? {
                Merge::Clean(_) => {
                    let reason = "the base branch changed workflow files: update the branch first";
                    return Ok(Err((Status::Outdated, reason.into())));
                }
                Merge::Conflicts(conflicts) => conflicts,
            };
            let others: Vec<_> = conflicts.iter().filter(|c| !is_workflow(&c.path)).collect();
            if !others.is_empty() {
                let found = others.iter().map(|c| format!("{}: {}", c.path, c.reason)).collect::<Vec<_>>();
                return refused(format!("other files are in conflict with the base branch:\n{}", found.join("\n")));
            }
            let mut resolutions = Resolutions::new();
            for conflict in &conflicts {
                let path = &conflict.path;
                let Some(edits) = by_path.get(path.as_str()) else {
                    return unusable(format!(
                        "{path}: it is in conflict with the base branch, and no edit says what it becomes"
                    ));
                };
                // The edits are about the base branch's version.
                let file = match self.edited(path, edits, base.get(path), sides).await? {
                    Ok(file) => file,
                    Err(reason) => return unusable(reason),
                };
                resolutions.insert(path.clone(), Resolution::Content(file.after.clone()));
                files.insert(path.clone(), file);
            }
            let merged = match tree::merge(client, repo, &commits, &resolutions).await? {
                Merge::Clean(merged) => merged,
                Merge::Conflicts(conflicts) => return refused(explain(&conflicts)),
            };
            // Without a conflict only one side changed a file.
            let one_side = |path: &str| if head.get(path) == last.get(path) { base.get(path) } else { head.get(path) };
            let current: Tree = base.keys().filter_map(|path| Some((path.clone(), one_side(path)?.clone()))).collect();
            (merged, vec![head_sha, base_sha.clone()], current)
        } else {
            (Merged::unchanged(head_tree), vec![head_sha], head.clone())
        };
        let mut updates = None;
        for (path, edits) in by_path {
            if files.contains_key(path) {
                continue;
            }
            let mut file = match self.edited(path, &edits, current.get(path), sides).await? {
                Ok(file) => file,
                Err(reason) => return unusable(reason),
            };
            if !head.contains_key(path) {
                if updates.is_none() {
                    updates = Some(self.updates(&last, &head).await?);
                }
                file.only.clone_from(&updates);
            }
            merged.set(path, &file.mode, &file.after);
            files.insert(path.to_owned(), file);
        }
        Ok(Ok(Prepared { branches, base_sha, files, merged, parents }))
    }

    /// A file after its edits, which are about the version `current`, the one
    /// the commit would have without them. The base branch must have it, and
    /// the pull request, too, unless the file is newer than its branch: no edit
    /// adds a file or brings back a deleted one.
    async fn edited(
        &self,
        path: &str,
        edits: &[&Edit],
        current: Option<&Entry>,
        [last, head, base]: [&Tree; 3],
    ) -> ApiResult<Result<File, String>> {
        let ours = head.get(path);
        let (current, theirs) = match (current, base.get(path)) {
            _ if ours.is_none() && last.contains_key(path) => {
                return Ok(Err(format!("{path}: the pull request deletes this file, so no edit may change it")));
            }
            (Some(current), Some(theirs)) => (current, theirs),
            (_, None) if ours.is_none() => {
                let why =
                    "only a file that the base branch has may change; neither it nor the pull request has this one";
                return Ok(Err(format!("{path}: {why}")));
            }
            (_, None) => {
                return Ok(Err(format!(
                    "{path}: only a file that the base branch has may change; this one is not there"
                )))
            }
            (None, Some(_)) => {
                let why = "only the base branch has this file, and this commit does not bring it along";
                return Ok(Err(format!("{path}: {why}")));
            }
        };
        if !theirs.is_file() || ours.is_some_and(|ours| !ours.is_file() || ours.mode != theirs.mode) {
            return Ok(Err(format!("{path}: it is not a regular file, or its mode changed")));
        }
        let (now, before) = tokio::try_join!(
            self.client.file_text(self.repo, &current.sha),
            self.client.file_text(self.repo, &theirs.sha)
        )?;
        let (Some(now), Some(before)) = (now, before) else {
            return Ok(Err(format!("{path}: it is not a text file")));
        };
        let after = edits::apply(&now, edits);
        Ok(after.map(|after| File { mode: theirs.mode.clone(), before, after, only: None }))
    }

    /// The versions the pull request itself brings into workflow files.
    async fn updates(&self, last: &Tree, head: &Tree) -> ApiResult<BTreeSet<Dependency>> {
        let mut found = BTreeSet::new();
        for (path, new) in head.iter().filter(|(path, new)| RuleSet::of(path).is_ok() && new.is_file()) {
            let Some(old) = last.get(path).filter(|old| old.is_file() && old.sha != new.sha) else { continue };
            let texts = tokio::try_join!(
                self.client.file_text(self.repo, &old.sha),
                self.client.file_text(self.repo, &new.sha)
            )?;
            if let (Some(old), Some(new)) = texts {
                found.extend(rules::updates(&old, &new));
            }
        }
        Ok(found)
    }
}

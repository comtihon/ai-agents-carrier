//! Changes that somebody proposes and carrier commits, once rules allow them.
//!
//! An agent that may not push a file reports the edits instead. `check` makes
//! the new files in memory and holds them against [`rules`]; `commit` does the
//! same again and writes only what was checked. Everything is read with the
//! main App; the client that writes comes from the caller.

mod diff;
mod edits;
mod incoming;
mod rules;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::ports::glob_match;
use carrier_core::{json, Value};
use carrier_net::jws::sha256;
use serde::Serialize;

use super::git::{Entry, Tree};
use super::tree::{self, Commits, Merge, Merged, Resolution, Resolutions};
use super::{may_lack_workflows, Branches};
use crate::github::api::{Installation, Repo};
use crate::github::apps::Needs;
use crate::github::pull_guard::{state_of, PullState};
use crate::github::GitHub;
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};
use crate::shared::signature::hex;
use edits::Change;
use rules::{RuleSet, Versions};

pub(super) use incoming::RunFiles;
pub(in crate::github) use incoming::{Incoming, Review};
pub(in crate::github) use rules::Kind;

/// Where GitHub keeps workflow files.
pub(super) const DIR: &str = ".github/workflows";
/// A reviewer must see everything, and a comment on GitHub holds 65536.
const MAX_DIFF: usize = 20_000;
const MAX_REASON: usize = 300;
/// The line of a commit message that says which check it was made of.
const TRAILER: &str = "Carrier-Change: ";

/// Whether GitHub may take the file for a workflow, however it is written.
pub(super) fn is_workflow(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.strip_prefix(DIR).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether two commits differ in workflow files.
pub(super) fn workflows_differ(a: &Tree, b: &Tree) -> bool {
    fn workflows(tree: &Tree) -> impl Iterator<Item = (&String, &Entry)> {
        tree.iter().filter(|(path, _)| is_workflow(path))
    }
    !workflows(a).eq(workflows(b))
}

/// What a step lets a change do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::github) struct Policy {
    /// Globs of the files it may touch.
    pub paths: Vec<String>,
    pub allow: BTreeSet<Kind>,
}

/// What a change is about and who writes it.
pub(in crate::github) struct Task<'a> {
    pub github: &'a GitHub,
    /// The main App's.
    pub client: &'a Installation,
    /// The App that commits; `None` = the main one.
    pub app: Option<&'a str>,
    pub repo: &'a Repo,
    pub number: u64,
    pub change: &'a Value,
    pub policy: &'a Policy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Allowed,
    Committed,
    /// A rule forbids it, or the pull request is not fit for it.
    Refused,
    /// The edits do not fit the files: whoever proposed them can correct that.
    Unusable,
    /// Something moved: bring the branch up to date and check again.
    Outdated,
    /// Carrier is not set up for it.
    Unavailable,
}

pub(in crate::github) enum Answer {
    Done(Value),
    /// The pull request was closed or merged.
    Over(String),
}

/// The new files, and how they get onto the branch.
struct Prepared {
    branches: Branches,
    base_sha: String,
    /// Path → mode, content on the base branch, new content.
    files: Files,
    merged: Merged,
    parents: Vec<String>,
}

struct File {
    mode: String,
    before: String,
    after: String,
}

/// Why there is nothing to commit.
struct Refusal {
    status: Status,
    reason: String,
    head_sha: String,
}

enum Look {
    Over(String),
    Refused(Refusal),
    Ready(Box<Prepared>),
}

impl Prepared {
    /// Identifies what a commit would do. A base branch that moved without
    /// touching these files makes no difference.
    fn digest(&self, task: &Task<'_>) -> String {
        let files: Vec<_> = self.files.iter().map(|(path, f)| json!([path, f.mode, f.before, f.after])).collect();
        let is_merge = self.parents.len() > 1;
        let (repo, head) = (task.repo.as_str().to_lowercase(), &self.branches.head_sha);
        hex(&sha256(json!([repo, task.number, head, is_merge, task.policy, files]).to_string()))
    }
}

impl Task<'_> {
    /// What the change would do, and whether it may. Writes nothing.
    pub async fn check(&self) -> ApiResult<Answer> {
        let ready = match self.look().await? {
            Look::Over(reason) => return Ok(Answer::Over(reason)),
            Look::Refused(Refusal { mut status, mut reason, head_sha }) => {
                // Updating the branch is of no use when nobody could commit afterwards.
                if status == Status::Outdated {
                    if let Err(why) = self.writer().await? {
                        (status, reason) = (Status::Unavailable, why);
                    }
                }
                return Ok(Answer::Done(json!({
                    "status": status, "reason": reason, "head_sha": head_sha, "base_sha": null, "digest": null,
                    "files": [], "diff": "",
                })));
            }
            Look::Ready(ready) => ready,
        };
        let diff = diff_of(&ready.files);
        let (status, reason) = match self.verdict(&ready, &diff).await? {
            Err(reason) => (Status::Refused, Some(reason)),
            Ok(()) => match self.writer().await? {
                Err(reason) => (Status::Unavailable, Some(reason)),
                Ok(_) => (Status::Allowed, None),
            },
        };
        Ok(Answer::Done(json!({
            "status": status, "reason": reason, "head_sha": ready.branches.head_sha, "base_sha": ready.base_sha,
            "digest": ready.digest(self), "files": ready.files.keys().collect::<Vec<_>>(),
            // Never a part of it, which would look like all of it.
            "diff": if diff.len() > MAX_DIFF { "" } else { &diff },
        })))
    }

    /// Commit the change if it still is what `checked`, an answer of
    /// [`Self::check`], allowed.
    pub async fn commit(&self, checked: &Value) -> ApiResult<Answer> {
        let answer = |status, reason: Option<String>, head: &str| {
            Ok(Answer::Done(json!({"status": status, "reason": reason, "head_sha": head})))
        };
        let [head, digest] = ["head_sha", "digest"].map(|key| text(&checked[key]));
        if checked["status"] != json!(Status::Allowed) || head.is_empty() || digest.is_empty() {
            return answer(Status::Refused, Some("`checked` is not a check that allowed the change".into()), &head);
        }
        let ready = match self.look().await? {
            Look::Over(reason) => return Ok(Answer::Over(reason)),
            // After the commit the edits are made already, so that is asked first.
            Look::Refused(refusal) if self.is_done(&refusal.head_sha, &head, &digest).await? => {
                return answer(Status::Committed, None, &refusal.head_sha);
            }
            Look::Refused(Refusal { status, reason, head_sha }) => return answer(status, Some(reason), &head_sha),
            Look::Ready(ready) => ready,
        };
        let now = &ready.branches.head_sha;
        if *now != head {
            if self.is_done(now, &head, &digest).await? {
                return answer(Status::Committed, None, now);
            }
            return answer(Status::Outdated, Some(format!("the branch is at {now} now")), now);
        }
        if let Err(reason) = self.verdict(&ready, &diff_of(&ready.files)).await? {
            return answer(Status::Refused, Some(reason), now);
        }
        if ready.digest(self) != digest {
            let reason = "the change is not the one that was checked: the files, the edits or the rules differ";
            return answer(Status::Outdated, Some(reason.into()), now);
        }
        let writer = match self.writer().await? {
            Ok(writer) => writer,
            Err(reason) => return answer(Status::Unavailable, Some(reason), now),
        };
        match self.write(&writer, &ready, &digest).await {
            Ok(Some(commit)) => answer(Status::Committed, None, &commit),
            Ok(None) => answer(Status::Outdated, Some("the branch moved meanwhile".into()), now),
            Err(error) if may_lack_workflows(&error) => {
                let reason = format!(
                    "{error}. The GitHub App that commits needs the permissions Contents: write and Workflows: write, \
                     and no rule of the repository may keep it from this branch"
                );
                answer(Status::Unavailable, Some(reason), now)
            }
            Err(error) if error.is(409) || error.is(422) => answer(Status::Outdated, Some(error.to_string()), now),
            Err(error) => Err(error),
        }
    }

    async fn writer(&self) -> ApiResult<Result<Installation, String>> {
        self.github.writer(self.app, self.client, self.repo, &Needs::WORKFLOWS).await
    }

    /// Whether `now` is the commit made of this check, before a restart.
    async fn is_done(&self, now: &str, checked: &str, digest: &str) -> ApiResult<bool> {
        if now.is_empty() || now == checked {
            return Ok(false);
        }
        let commit = self.client.commit(self.repo, now).await?;
        let from_checked = items(&commit["parents"]).first().is_some_and(|parent| parent["sha"] == checked);
        let trailer = format!("{TRAILER}{digest}");
        Ok(from_checked && text(&commit["commit"]["message"]).lines().any(|line| line == trailer))
    }

    /// Store the files and move the branch, unless somebody else moved it.
    async fn write(&self, writer: &Installation, ready: &Prepared, digest: &str) -> ApiResult<Option<String>> {
        let tree = ready.merged.create(writer, self.repo).await?;
        let parents: Vec<&str> = ready.parents.iter().map(String::as_str).collect();
        let commit = writer.create_commit(self.repo, &self.message(ready, digest), &tree, &parents).await?;
        // GitHub would also accept the commit for a branch that was set back.
        if self.client.branch_sha(self.repo, &ready.branches.head).await? != ready.branches.head_sha {
            return Ok(None);
        }
        writer.move_branch(self.repo, &ready.branches.head, &commit).await?;
        tracing::info!(
            repo = self.repo.as_str(), number = self.number, app = self.app.unwrap_or("main"), commit, digest,
            files = ?ready.files.keys().collect::<Vec<_>>(), "GitHub: committed a checked change"
        );
        Ok(Some(commit))
    }

    fn message(&self, ready: &Prepared, digest: &str) -> String {
        let names: Vec<_> = ready.files.keys().map(|path| path.rsplit('/').next().unwrap_or(path)).collect();
        let what = match names[..] {
            [name] => plain(name, 50),
            _ => format!("{} files", names.len()),
        };
        let reason = Change::of(self.change).map(|change| plain(&change.reason, MAX_REASON)).unwrap_or_default();
        let reason = if reason.is_empty() { String::new() } else { format!("Proposed because: {reason}\n\n") };
        format!("ci: update {what}\n\n{reason}{TRAILER}{digest}")
    }

    /// Hold the new files against the rules.
    async fn verdict(&self, ready: &Prepared, diff: &str) -> ApiResult<Result<(), String>> {
        let mut known = BTreeSet::new();
        if has_new_pins(&ready.files) {
            for commit in [&ready.branches.head_sha, &ready.base_sha] {
                let Some((_, tree)) = self.client.tree(self.repo, commit).await? else { continue };
                known.extend(pins(self.client, self.repo, &tree).await?);
            }
        }
        let violations = violations(&ready.files, &self.policy.allow, &known, diff);
        Ok(if violations.is_empty() { Ok(()) } else { Err(violations.join("\n")) })
    }

    /// Make the new files of the change, in memory.
    async fn look(&self) -> ApiResult<Look> {
        let (client, repo) = (self.client, self.repo);
        let pr = client.pull(repo, self.number).await?;
        if let PullState::Over(reason) = state_of(&pr, repo, self.number) {
            return Ok(Look::Over(reason));
        }
        let head_sha = text(&pr["head"]["sha"]);
        let with = |status, reason: String| Ok(Look::Refused(Refusal { status, reason, head_sha: head_sha.clone() }));
        let refused = |reason: String| with(Status::Refused, reason);
        let unusable = |reason: String| with(Status::Unusable, reason);
        let change = match Change::of(self.change) {
            Ok(change) => change,
            Err(reason) => return unusable(reason),
        };
        let outside: Vec<_> = change
            .by_path()
            .into_keys()
            .filter(|path| !self.policy.paths.iter().any(|glob| glob_match(glob, path)))
            .map(|path| format!("{path}: this step's paths do not cover the file"))
            .collect();
        if !outside.is_empty() {
            return refused(outside.join("\n"));
        }
        let branches = match Branches::of(client, repo, &pr).await? {
            Ok(branches) => branches,
            Err(reason) => return refused(reason),
        };
        let base_sha = client.branch_sha(repo, &branches.base).await?;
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

        let mut files = Files::new();
        let (mut merged, parents, mut current) = if workflows_differ(&last, &base) {
            let conflicts = match tree::merge(client, repo, &commits, &Resolutions::new()).await? {
                Merge::Clean(_) => {
                    let reason = "the base branch changed workflow files: update the branch first";
                    return with(Status::Outdated, reason.into());
                }
                Merge::Conflicts(conflicts) => conflicts,
            };
            let others: Vec<_> = conflicts.iter().filter(|c| !is_workflow(&c.path)).collect();
            if !others.is_empty() {
                let found = others.iter().map(|c| format!("{}: {}", c.path, c.reason)).collect::<Vec<_>>();
                return refused(format!("other files are in conflict with the base branch:\n{}", found.join("\n")));
            }
            let by_path = change.by_path();
            let mut resolutions = Resolutions::new();
            for conflict in &conflicts {
                let path = &conflict.path;
                let Some(edits) = by_path.get(path.as_str()) else {
                    return unusable(format!(
                        "{path}: it is in conflict with the base branch, and no edit says what it becomes"
                    ));
                };
                // The edits are about the base branch's version.
                let file = match self.edited(path, edits, base.get(path), [&head, &base]).await? {
                    Ok(file) => file,
                    Err(reason) => return unusable(reason),
                };
                resolutions.insert(path.clone(), Resolution::Content(file.after.clone()));
                files.insert(path.clone(), file);
            }
            let merged = match tree::merge(client, repo, &commits, &resolutions).await? {
                Merge::Clean(merged) => merged,
                Merge::Conflicts(conflicts) => return refused(super::explain(&conflicts)),
            };
            // Without a conflict only one side changed a file.
            let one_side = |path: &str| if head.get(path) == last.get(path) { base.get(path) } else { head.get(path) };
            let current: Tree = base.keys().filter_map(|path| Some((path.clone(), one_side(path)?.clone()))).collect();
            (merged, vec![head_sha.clone(), base_sha.clone()], current)
        } else {
            (Merged::unchanged(head_tree), vec![head_sha.clone()], head.clone())
        };
        current.retain(|path, _| !files.contains_key(path));
        for (path, edits) in change.by_path() {
            if files.contains_key(path) {
                continue;
            }
            let file = match self.edited(path, &edits, current.get(path), [&head, &base]).await? {
                Ok(file) => file,
                Err(reason) => return unusable(reason),
            };
            merged.set(path, &file.mode, &file.after);
            files.insert(path.to_owned(), file);
        }
        Ok(Look::Ready(Box::new(Prepared { branches, base_sha, files, merged, parents })))
    }

    /// A file after its edits, which are about the version `current`. Both
    /// sides must have it as a regular file of the same mode.
    async fn edited(
        &self,
        path: &str,
        edits: &[&edits::Edit],
        current: Option<&Entry>,
        [head, base]: [&Tree; 2],
    ) -> ApiResult<Result<File, String>> {
        let (Some(current), Some(ours), Some(theirs)) = (current, head.get(path), base.get(path)) else {
            return Ok(Err(format!("{path}: only a file that the pull request and the base branch have may change")));
        };
        if !ours.is_file() || !theirs.is_file() || ours.mode != theirs.mode {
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
        Ok(after.map(|after| File { mode: ours.mode.clone(), before, after }))
    }
}

type Files = BTreeMap<String, File>;

/// Every rule that `files` break. `known` are the [`pins`] in use.
fn violations(files: &Files, allow: &BTreeSet<Kind>, known: &BTreeSet<String>, diff: &str) -> Vec<String> {
    files.iter().flat_map(|(path, file)| rules_broken(path, file, allow, known)).chain(too_large(diff)).collect()
}

/// The same for one of them.
fn rules_broken(path: &str, file: &File, allow: &BTreeSet<Kind>, known: &BTreeSet<String>) -> Vec<String> {
    match RuleSet::of(path) {
        Ok(rules) => {
            let versions = Versions { path, before: &file.before, after: &file.after };
            rules.check(&versions, allow, known).iter().map(ToString::to_string).collect()
        }
        Err(why) => vec![format!("{path}: {why}")],
    }
}

fn too_large(diff: &str) -> Option<String> {
    let why = || format!("the change is too large to be reviewed (more than {MAX_DIFF} bytes)");
    (diff.len() > MAX_DIFF).then(why)
}

fn diff_of(files: &Files) -> String {
    files.iter().map(|(path, file)| diff::unified(path, &file.before, &file.after)).collect()
}

/// The actions and images that the workflows of a commit use.
async fn pins(client: &Installation, repo: &Repo, tree: &Tree) -> ApiResult<BTreeSet<String>> {
    let files = tree.iter().filter(|(path, entry)| RuleSet::of(path).is_ok() && entry.is_file());
    let blobs: BTreeSet<&String> = files.map(|(_, entry)| &entry.sha).collect();
    let mut known = BTreeSet::new();
    for blob in blobs {
        known.extend(rules::pins(&client.file_text(repo, blob).await?.unwrap_or_default()));
    }
    Ok(known)
}

fn has_new_pins(files: &Files) -> bool {
    files.values().any(|file| has_new_pin(&file.before, &file.after))
}

/// Whether a changed line pins something to a commit or a digest.
fn has_new_pin(before: &str, after: &str) -> bool {
    let old: BTreeSet<&str> = before.lines().collect();
    let long_hex = |word: &str| word.len() >= 40 && word.bytes().all(|b| b.is_ascii_hexdigit());
    let pins = |line: &str| line.split(|c: char| !c.is_ascii_alphanumeric()).any(long_hex);
    after.lines().any(|line| !old.contains(line) && pins(line))
}

/// Text of an agent as part of one line of a commit message, without what
/// GitHub gives a meaning there: `[skip ci]`, `@name`, `#1`.
fn plain(text: &str, limit: usize) -> String {
    let allowed = |c: char| c.is_ascii_alphanumeric() || " .,:;()/-_+=".contains(c);
    let text: String = text.chars().map(|c| if allowed(c) { c } else { ' ' }).collect();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    text.chars().take(limit).collect::<String>().trim_end().to_owned()
}

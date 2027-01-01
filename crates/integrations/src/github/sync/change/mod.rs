//! Changes that somebody proposes and carrier commits, once rules allow them.
//!
//! An agent that may not push a file reports the edits instead. `check` makes
//! the new files in memory and holds them against [`rules`]; `commit` does the
//! same again and writes only what was checked. Everything is read with the
//! main App; the client that writes comes from the caller.

mod diff;
mod edits;
mod incoming;
mod look;
mod rules;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::{json, Error, Value};
use carrier_net::jws::sha256;
use serde::Serialize;

use super::git::{Entry, Tree};
use super::tree::Merged;
use super::{may_lack_workflows, Branches};
use crate::github::api::{Installation, Repo};
use crate::github::apps::Needs;
use crate::github::limits::{Unusable, Use};
use crate::github::GitHub;
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};
use crate::shared::signature::hex;
use edits::Change;
use rules::{Dependency, RuleSet, Versions};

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
    pub app: Option<Use<'a>>,
    pub repo: &'a Repo,
    pub number: u64,
    pub change: &'a Value,
    pub policy: &'a Policy,
    /// Who approved this very change although the rules forbid it.
    pub approval: Option<&'a Approval>,
}

/// A person's approval of a checked change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::github) struct Approval {
    /// The digest of the check they saw.
    pub digest: String,
    pub by: String,
}

impl Approval {
    /// The last word of the approval step `step` in the run's history, if it
    /// is a yes of somebody carrier knows.
    pub fn of(history: &Value, step: &str) -> Option<Self> {
        let last = items(history).iter().rev().find(|entry| entry["step_id"] == step)?;
        let digest = text(&last["about"]);
        let counts = last["approved"] == json!(true) && last["verified"] == json!(true) && !digest.is_empty();
        counts.then(|| Self { digest, by: text(&last["approver_name"]) })
    }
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
    /// Of a file that only the base branch has: the versions the pull request
    /// brings elsewhere, which are all that may come here.
    only: Option<BTreeSet<Dependency>>,
}

/// Why there is nothing to commit.
struct Refusal {
    status: Status,
    reason: String,
    head_sha: String,
    /// Empty when it was not asked for.
    base_sha: String,
}

enum Look {
    Over(String),
    Refused(Refusal),
    Ready(Box<Prepared>),
}

impl Prepared {
    /// Identifies what a commit would do. A base branch that moved without
    /// touching these files makes no difference, unless one of them is only
    /// there: whoever reviewed that looked at what else the branch has.
    fn digest(&self, task: &Task<'_>) -> String {
        let files: Vec<_> = self.files.iter().map(|(path, f)| json!([path, f.mode, f.before, f.after])).collect();
        let merge = match self.files.values().any(|file| file.only.is_some()) {
            true => json!(self.base_sha),
            false => json!(self.parents.len() > 1),
        };
        let (repo, head) = (task.repo.as_str().to_lowercase(), &self.branches.head_sha);
        hex(&sha256(json!([repo, task.number, head, merge, task.policy, files]).to_string()))
    }
}

impl Task<'_> {
    /// What the change would do, and whether it may. Writes nothing.
    pub async fn check(&self) -> ApiResult<Answer> {
        let ready = match self.look().await? {
            Look::Over(reason) => return Ok(Answer::Over(reason)),
            Look::Refused(Refusal { mut status, mut reason, head_sha, .. }) => {
                // Updating the branch is of no use when nobody could commit afterwards.
                if status == Status::Outdated {
                    if let Err(why) = self.writer().await? {
                        (status, reason) = (Status::Unavailable, lacking(why)?);
                    }
                }
                return Ok(Answer::Done(json!({
                    "status": status, "reason": reason, "head_sha": head_sha, "base_sha": null, "digest": null,
                    "files": [], "diff": "", "approvable": false,
                })));
            }
            Look::Ready(ready) => ready,
        };
        let diff = diff_of(&ready.files);
        let mut approvable = false;
        let (status, reason) = match self.verdict(&ready, &diff).await? {
            Err(reason) => {
                approvable = may_be_approved(&ready.files, &diff) && self.writer().await?.is_ok();
                (Status::Refused, Some(reason))
            }
            Ok(()) => match self.writer().await? {
                Err(why) => (Status::Unavailable, Some(lacking(why)?)),
                Ok(_) => {
                    approvable = true;
                    (Status::Allowed, None)
                }
            },
        };
        Ok(Answer::Done(json!({
            "status": status, "reason": reason, "head_sha": ready.branches.head_sha, "base_sha": ready.base_sha,
            "approvable": approvable, "digest": ready.digest(self), "files": ready.files.keys().collect::<Vec<_>>(),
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
        let approved = self.approval.is_some_and(|approval| approval.digest == digest);
        let may = checked["status"] == json!(Status::Allowed) || (approved && checked["approvable"] == json!(true));
        if !may || head.is_empty() || digest.is_empty() {
            let reason = "`checked` is not a check that allowed the change, and nobody approved exactly this change";
            return answer(Status::Refused, Some(reason.into()), &head);
        }
        // What no longer fits because of a newer base branch can fit it again.
        let refused = |status, reason, base: &str, head: &str| match text(&checked["base_sha"]) {
            before if base.is_empty() || base == before => answer(status, Some(reason), head),
            _ => answer(Status::Outdated, Some(format!("the base branch is at {base} now. {reason}")), head),
        };
        let ready = match self.look().await? {
            Look::Over(reason) => return Ok(Answer::Over(reason)),
            // After the commit the edits are made already, so that is asked first.
            Look::Refused(refusal) if self.is_done(&refusal.head_sha, &head, &digest).await? => {
                return answer(Status::Committed, None, &refusal.head_sha);
            }
            Look::Refused(Refusal { status, reason, head_sha, base_sha }) => {
                return refused(status, reason, &base_sha, &head_sha);
            }
            Look::Ready(ready) => ready,
        };
        let now = &ready.branches.head_sha;
        if *now != head {
            if self.is_done(now, &head, &digest).await? {
                return answer(Status::Committed, None, now);
            }
            return answer(Status::Outdated, Some(format!("the branch is at {now} now")), now);
        }
        let diff = diff_of(&ready.files);
        if approved {
            if !may_be_approved(&ready.files, &diff) {
                return answer(Status::Refused, Some("nobody can have seen all of this change".into()), now);
            }
        } else if let Err(reason) = self.verdict(&ready, &diff).await? {
            return refused(Status::Refused, reason, &ready.base_sha, now);
        }
        if ready.digest(self) != digest {
            let reason = "the change is not the one that was checked: the files, the edits, the rules or the base \
                          branch differ";
            return answer(Status::Outdated, Some(reason.into()), now);
        }
        let writer = match self.writer().await? {
            Ok(writer) => writer,
            Err(why) => return answer(Status::Unavailable, Some(lacking(why)?), now),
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

    async fn writer(&self) -> ApiResult<Result<Installation, Unusable>> {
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
            repo = self.repo.as_str(), number = self.number, app = self.app.map_or("main", |wanted| wanted.app), commit, digest,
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
        let by = self.approval.filter(|approval| approval.digest == digest).map(|approval| plain(&approval.by, 80));
        let by = by.map(|by| format!("Approved in carrier by {by}\n\n")).unwrap_or_default();
        format!("ci: update {what}\n\n{reason}{by}{TRAILER}{digest}")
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
}

/// What the answer says when the App cannot be used. A limit is an error
/// instead: nothing the workflow goes on with would help.
fn lacking(why: Unusable) -> ApiResult<String> {
    match why {
        Unusable::Lacking(why) => Ok(why),
        limited @ Unusable::Limited(_) => Err(Error::from(limited).into()),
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
            let versions = Versions { path, before: &file.before, after: &file.after, only: file.only.as_ref() };
            rules.check(&versions, allow, known).iter().map(ToString::to_string).collect()
        }
        Err(why) => vec![format!("{path}: {why}")],
    }
}

/// Whether a person can decide about it: they see all of it, and the files are
/// workflows as GitHub reads them.
fn may_be_approved(files: &Files, diff: &str) -> bool {
    !diff.is_empty() && too_large(diff).is_none() && files.keys().all(|path| RuleSet::of(path).is_ok())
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

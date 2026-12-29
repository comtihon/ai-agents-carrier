//! `fix_base`: one pull request that repairs the base branch, for all that are
//! blocked by it.
//!
//! It begins with a commit without changes, because GitHub opens no pull
//! request without a commit. A coder works on it like on any other.

use std::time::Duration;

use carrier_core::model::WorkflowRef;
use carrier_core::{json, Error, Value};
use chrono::Utc;
use serde::Serialize;

use super::health::{Case, Patient, Standing};
use super::notes::{fix_key, key, End, Fix, How, Name, KEEP};
use super::tip::Tip;
use super::BRANCH;
use crate::github::api::{Installation, NewPull, Repo};
use crate::github::apps::Needs;
use crate::github::limits::{is_limit, Place};
use crate::github::sync::{Commits, Writers};
use crate::shared::http::{ApiError, ApiResult};
use crate::shared::json::{cut, text};

/// Long enough to open a pull request. Whoever holds it may change the note
/// about the repair.
pub(super) const LOCK: Duration = Duration::from_secs(120);
/// Repairs opened for one base branch in a week, whatever becomes of them.
const PER_WEEK: u32 = 3;
const WEEK: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_DIAGNOSIS: usize = 4000;

/// A pull request, or a branch by itself, that needs the branch repaired.
pub(in crate::github) struct Blocked<'a> {
    pub patient: Patient<'a>,
    pub installation: &'a str,
    /// The rule that started the run; empty when somebody did by hand.
    pub rule: String,
    /// What an agent found out; empty when the checks alone tell.
    pub diagnosis: String,
    /// Creates the branch when the main App may not, because of workflow files
    /// the base branch has already.
    pub fallback_app: Option<&'a str>,
    /// The workflow that names it.
    pub workflow: &'a WorkflowRef,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    /// For the pull request `url`.
    Waiting,
    /// The pull request needs what is new on its base branch first.
    Outdated,
    /// Carrier opens none; `reason` says why.
    Person,
}

pub(in crate::github) enum Answer {
    /// The pull request was closed or merged.
    Over(String),
    Done(Value),
    /// Another run opens the repair right now.
    Busy,
}

enum Found {
    Repair(Box<Fix>),
    /// It was merged a moment ago.
    Merged(u64),
}

/// Held by whoever works on the repair of `base`.
pub(super) fn lock_key(repo: &Repo, base: &str) -> String {
    key("base-lock", repo, base)
}

/// Why no repair is opened.
enum Failure {
    Refused(String),
    Error(ApiError),
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        // A limit of an App is the step's error, not a reason to ask a person.
        if error.error.is_transient() || is_limit(&error) {
            Self::Error(error)
        } else {
            Self::Refused(error.to_string())
        }
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Error(error.into())
    }
}

/// Text of an agent that cannot leave the code block it is put into.
fn quoted(text: &str) -> String {
    cut(text.trim(), MAX_DIAGNOSIS).replace("```", "'''")
}

impl Blocked<'_> {
    /// Repair `branch`, whose checks are red at the commit `sha`. No pull request
    /// waits for it. The checks of a merge are often others than those of a pull
    /// request, so whether a commit can help is for the checks of the repair.
    pub async fn fix_branch(&self, branch: &str, sha: &str) -> ApiResult<Answer> {
        let Patient { client, repo, own_slug, .. } = self.patient;
        if branch.starts_with(BRANCH) {
            return Ok(person("this branch repairs another one"));
        }
        let tip = Tip::of(client, repo, branch, own_slug).await?;
        if !tip.sha.eq_ignore_ascii_case(sha) {
            return Ok(outdated(&format!("{branch} has a newer commit, whose checks tell")));
        }
        let checks = tip.red();
        if checks.is_empty() {
            return Ok(outdated(&format!("no check of {branch} is red any more")));
        }
        let default = client.default_branch(repo).await?;
        let pr = json!({"base": {"ref": branch, "repo": {"default_branch": default}}});
        let case = Case { pr, head: String::new(), base: branch.to_owned(), tip, checks: Vec::new(), repair: None };
        Ok(match self.locked(&case, &checks).await? {
            None => Answer::Busy,
            Some(Ok(Found::Repair(fix))) => waiting(&fix),
            Some(Ok(Found::Merged(number))) => outdated(&format!("#{number} just repaired {branch}")),
            Some(Err(why)) => person(&why),
        })
    }

    /// Find or open the repair while nobody else does; `None` when somebody
    /// does. The inner error says why there is none.
    async fn locked(&self, case: &Case, checks: &[Name]) -> ApiResult<Option<Result<Found, String>>> {
        let claims = &self.patient.github.claims;
        let lock = lock_key(self.patient.repo, &case.base);
        if !claims.claim(&lock, LOCK).await? {
            return Ok(None);
        }
        let found = self.find_or_open(case, checks).await;
        claims.release(&lock).await?;
        match found {
            Ok(found) => Ok(Some(Ok(found))),
            Err(Failure::Refused(why)) => Ok(Some(Err(why))),
            Err(Failure::Error(error)) => Err(error),
        }
    }

    pub async fn fix(&self) -> ApiResult<Answer> {
        let case = match self.patient.read().await? {
            Ok(case) => case,
            Err(over) => return Ok(Answer::Over(over)),
        };
        if case.is_base_fix() {
            // Never one repair for another.
            return Ok(person("this pull request repairs the base branch itself"));
        }
        if case.is_fork_update(self.patient.repo) {
            // What a fork lacks often comes from upstream, or never will.
            return Ok(person("this pull request brings a fork up to date"));
        }
        let checks: Vec<Name> = case.red().map(Name::from).collect();
        if checks.is_empty() {
            return Ok(person("no check of the pull request is red"));
        }
        match self.patient.standing(&case).await? {
            Standing::Outdated => {
                return Ok(outdated(&format!(
                    "the pull request lacks commits of {}, which may be all it needs",
                    case.base
                )));
            }
            Standing::Passes => return Ok(person(&format!("{} passes the same checks", case.base))),
            Standing::Broken | Standing::Unsure => {}
        }
        let (fix, why) = match self.locked(&case, &checks).await? {
            None => return Ok(Answer::Busy),
            Some(Ok(Found::Repair(fix))) => (Some(fix), String::new()),
            Some(Ok(Found::Merged(number))) => {
                return Ok(outdated(&format!("#{number} just repaired {}", case.base)));
            }
            Some(Err(why)) => (None, why),
        };
        let wait = self.patient.wait_for(&case, self.installation, &self.rule, fix.is_none());
        self.patient.notes().save_wait(&wait).await?;
        Ok(match fix {
            Some(fix) => waiting(&fix),
            None => person(&why),
        })
    }

    async fn find_or_open(&self, case: &Case, checks: &[Name]) -> Result<Found, Failure> {
        let (repo, notes) = (self.patient.repo, self.patient.notes());
        let mut known: Option<Fix> = notes.read(&fix_key(repo.as_str(), &case.base)).await?;
        let open = self.patient.client.open_pulls(repo).await?;
        let bot = format!("{}[bot]", self.patient.own_slug);
        let ours = |pr: &&Value| {
            text(&pr["head"]["ref"]).starts_with(BRANCH)
                && text(&pr["base"]["ref"]) == case.base
                && text(&pr["head"]["repo"]["full_name"]).eq_ignore_ascii_case(repo.as_str())
                && text(&pr["user"]["login"]).eq_ignore_ascii_case(&bot)
        };
        let fix = |pr: &Value, start: String| Fix {
            repo: repo.as_str().to_owned(),
            base: case.base.clone(),
            number: pr["number"].as_u64().unwrap_or_default(),
            url: text(&pr["html_url"]),
            installation: self.installation.to_owned(),
            run_id: self.patient.run_id.to_owned(),
            rule: self.rule.clone(),
            checks: checks.to_vec(),
            diagnosis: quoted(&self.diagnosis),
            start,
            opened: Utc::now(),
            attempts: 0,
            last_run: None,
            end: None,
            helped_before: None,
            from_branch: case.is_branch(),
        };
        if let Some(known) = known.as_mut().filter(|known| known.end.is_none()) {
            let is_it = |pr: &&Value| pr["number"].as_u64() == Some(known.number);
            // One that is not listed ended, and `github.reconcile` did not get to it yet.
            known.end = match open.iter().find(is_it) {
                Some(_) => None,
                None => End::of(&self.patient.client.pull(repo, known.number).await?),
            };
            match known.end {
                None => self.join(known, checks, case.is_branch()),
                Some(End { how: How::Merged, .. }) if case.repair.is_some() => {
                    notes.save_fix(known).await?;
                    return Ok(Found::Merged(known.number));
                }
                Some(_) => {}
            }
            notes.save_fix(known).await?;
            if known.end.is_none() {
                return Ok(Found::Repair(Box::new(known.clone())));
            }
        }
        let found = open.iter().find(ours);
        let fix = match found {
            // Carrier stopped between opening it and writing that down.
            Some(pr) => {
                if text(&pr["head"]["ref"]).starts_with(&branch_at(&case.tip.sha)) {
                    self.opened_at(&case.tip.sha).await?;
                }
                fix(pr, String::new())
            }
            None => {
                self.check_branch(case, &open).await?;
                let (pr, start) = self.open(case, checks).await?;
                fix(&pr, start)
            }
        };
        let fix = Fix { helped_before: known.and_then(|known| known.helped()), ..fix };
        notes.save_fix(&fix).await?;
        Ok(Found::Repair(Box::new(fix)))
    }

    /// The open repair is for this pull request, too.
    fn join(&self, fix: &mut Fix, checks: &[Name], is_branch: bool) {
        let more: Vec<Name> = checks.iter().filter(|name| !fix.checks.contains(name)).cloned().collect();
        fix.checks.extend(more);
        // A pull request waits for it now, which shows that a commit is needed.
        fix.from_branch &= is_branch;
        if fix.diagnosis.is_empty() {
            fix.diagnosis = quoted(&self.diagnosis);
        }
    }

    /// Never open another repair of this commit.
    async fn opened_at(&self, tip: &str) -> Result<(), Error> {
        self.patient.github.claims.note(&once_key(self.patient.repo, tip), "opened", KEEP).await
    }

    /// Refuse the branch of somebody's unfinished work: its own pull request is
    /// where that gets repaired.
    async fn check_branch(&self, case: &Case, open: &[Value]) -> Result<(), Failure> {
        let repo = self.patient.repo;
        if text(&case.pr["base"]["repo"]["default_branch"]) == case.base {
            return Ok(());
        }
        let is_it = |pr: &&Value| {
            text(&pr["head"]["ref"]) == case.base
                && text(&pr["head"]["repo"]["full_name"]).eq_ignore_ascii_case(repo.as_str())
        };
        let Some(own) = open.iter().find(is_it) else { return Ok(()) };
        if self.patient.client.is_branch_protected(repo, &case.base).await? {
            return Ok(());
        }
        Err(Failure::Refused(format!("{} has the pull request #{} of its own", case.base, own["number"])))
    }

    /// Open the pull request; it, and its first commit.
    async fn open(&self, case: &Case, checks: &[Name]) -> Result<(Value, String), Failure> {
        let (repo, claims) = (self.patient.repo, &self.patient.github.claims);
        let once = once_key(repo, &case.tip.sha);
        // Not for longer before there is one: carrier may stop in between.
        if !claims.claim(&once, LOCK).await? {
            let why = format!("carrier already opened a pull request that repairs {} at this commit", case.base);
            return Err(Failure::Refused(why));
        }
        let mut slot = None;
        for number in 1..=PER_WEEK {
            let name = key("base-fixes", repo, &format!("{}:{number}", case.base));
            if claims.claim(&name, WEEK).await? {
                slot = Some(name);
                break;
            }
        }
        let opened = match &slot {
            Some(_) => self.create(case, checks).await,
            None => Err(Failure::Refused(format!("carrier repaired {} {PER_WEEK} times within a week", case.base))),
        };
        match &opened {
            Ok(_) => self.opened_at(&case.tip.sha).await?,
            // Nothing was opened, so it does not count.
            Err(_) => {
                for name in slot.iter().chain([&once]) {
                    claims.release(name).await?;
                }
            }
        }
        opened
    }

    async fn writer(&self, needs: &Needs) -> Result<Installation, Failure> {
        let Patient { github, client, repo, .. } = self.patient;
        github.writer(None, client, repo, needs).await?.map_err(|why| Failure::Refused(why.to_string()))
    }

    async fn create(&self, case: &Case, checks: &[Name]) -> Result<(Value, String), Failure> {
        let repo: &Repo = self.patient.repo;
        let files = self.writer(&Needs::COMMIT).await?;
        let pulls = self.writer(&Needs::OPEN).await?;
        let tree = files.tree_id(repo, &case.tip.sha).await?;
        let message = format!("Start the repair of {}\n\nWithout changes: they follow.", case.base);
        let branch = format!("{}-{}", branch_at(&case.tip.sha), Utc::now().timestamp());
        let commit = {
            let (message, tree, tip, branch) = (&message, &tree, &case.tip.sha, &branch);
            let write = |writer: Installation| async move {
                let commit = writer.create_commit(repo, message, tree, &[tip]).await?;
                writer.create_branch(repo, branch, &commit).await?;
                Ok(commit)
            };
            let writers = Writers {
                github: self.patient.github,
                app: None,
                fallback: self.fallback_app,
                workflow: Some(self.workflow),
                place: Place::Branch { base: &case.base, written: branch },
            };
            writers.write(&files, repo, &self.compared(case).await?, write).await?
        };
        let pull = NewPull {
            title: format!("Fix the failing checks of {}", case.base),
            head: branch,
            base: case.base.clone(),
            body: self.body(case, checks),
            draft: false,
        };
        let pr = match pulls.create_pull(repo, &pull).await {
            Ok(pr) => pr,
            Err(refused) => {
                tracing::warn!(repo = repo.as_str(), base = case.base, error = %refused, "GitHub: no base repair opened");
                if let Err(error) = files.delete_branch(repo, &pull.head).await {
                    tracing::warn!(repo = repo.as_str(), branch = pull.head, %error, "GitHub: the branch stays");
                }
                return Err(refused.into());
            }
        };
        tracing::info!(repo = repo.as_str(), base = case.base, number = %pr["number"], "GitHub: opened a base repair");
        Ok((pr, commit))
    }

    /// What decides whether the branch needs the permission Workflows: files
    /// that differ from those of the default branch.
    async fn compared(&self, case: &Case) -> ApiResult<Commits> {
        let default = text(&case.pr["base"]["repo"]["default_branch"]);
        let default = if self.fallback_app.is_none() || default.is_empty() || default == case.base {
            case.tip.sha.clone()
        } else {
            self.patient.client.branch_sha(self.patient.repo, &default).await?
        };
        Ok(Commits { base: default.clone(), ours: default, theirs: case.tip.sha.clone() })
    }

    fn body(&self, case: &Case, checks: &[Name]) -> String {
        let names: Vec<String> =
            checks.iter().map(|check| format!("- {}", check.name.replace(['`', '@'], ""))).collect();
        let found = match quoted(&self.diagnosis) {
            text if text.is_empty() => String::new(),
            text => format!("What an agent found out about it:\n\n```\n{text}\n```\n\n"),
        };
        let (plan, waiting) = if case.is_branch() {
            let plan =
                "The first commit is empty and shows whether the checks of a pull request fail, too. If they do, \
                        an agent repairs that here and another one validates it. If they do not, no commit helps and a \
                        person is asked.";
            (plan, "Pull requests that wait for it".to_owned())
        } else {
            let plan = "carrier repairs that here. The first commit is empty; the changes follow within some minutes, \
                        and another agent validates them.";
            (plan, format!("The pull requests that wait for it, such as #{}, ", self.patient.number).trim().to_owned())
        };
        format!(
            "These checks fail on `{base}` at {tip}, whatever a pull request changes:\n\n{names}\n\n{found}{plan}\n\n\
             When the label `carrier-approved` is there, a person merges this pull request, unless the merge workflow \
             of this repository has `BASE_FIXES` set. {waiting} continue by themselves afterwards. Close this one if \
             you fix `{base}` in another way.",
            base = case.base,
            tip = case.tip.sha,
            names = names.join("\n"),
        )
    }
}

/// Held for a commit of a base branch that got its repair.
fn once_key(repo: &Repo, tip: &str) -> String {
    key("base-fix", repo, tip)
}

/// What the branch of a repair of this commit begins with.
fn branch_at(tip: &str) -> String {
    format!("{BRANCH}{}", tip.get(..8).unwrap_or(tip))
}

fn waiting(fix: &Fix) -> Answer {
    Answer::Done(json!({"status": Status::Waiting, "number": fix.number, "url": fix.url, "reason": null}))
}

fn without_repair(status: Status, reason: &str) -> Answer {
    Answer::Done(json!({"status": status, "number": null, "url": null, "reason": reason}))
}

fn outdated(reason: &str) -> Answer {
    without_repair(Status::Outdated, reason)
}

fn person(reason: &str) -> Answer {
    without_repair(Status::Person, reason)
}

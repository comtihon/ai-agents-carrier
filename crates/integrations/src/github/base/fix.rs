//! `fix_base`: one pull request that repairs the base branch, for all that are
//! blocked by it.
//!
//! It begins with a commit without changes, because GitHub opens no pull
//! request without a commit. A coder works on it like on any other.

use std::time::Duration;

use carrier_core::{json, Error, Value};
use chrono::Utc;
use serde::Serialize;

use super::health::{Case, Patient};
use super::notes::{fix_key, key, Fix, Name, Wait};
use super::BRANCH;
use crate::github::api::{Installation, NewPull, Repo};
use crate::github::apps::Needs;
use crate::shared::http::{ApiError, ApiResult};
use crate::shared::json::{cut, text};

/// Long enough to open a pull request.
const LOCK: Duration = Duration::from_secs(120);
/// Repairs opened for one base branch in a week, whatever becomes of them.
const PER_WEEK: u32 = 3;
const WEEK: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_DIAGNOSIS: usize = 4000;

/// A pull request that needs its base branch repaired.
pub(in crate::github) struct Blocked<'a> {
    pub patient: Patient<'a>,
    pub installation: &'a str,
    pub run_id: &'a str,
    /// The rule that started the run; empty when somebody did by hand.
    pub rule: String,
    /// What an agent found out; empty when the checks alone tell.
    pub diagnosis: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    /// For the pull request `url`.
    Waiting,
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

/// Why no repair is opened.
enum Failure {
    Refused(String),
    Error(ApiError),
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        if error.error.is_transient() {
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
        if case.is_base_green() {
            return Ok(person(&format!("{} passes the same checks", case.base)));
        }
        let claims = &self.patient.github.claims;
        let lock = key("base-lock", self.patient.repo, &case.base);
        if !claims.claim(&lock, LOCK).await? {
            return Ok(Answer::Busy);
        }
        let found = self.find_or_open(&case, &checks).await;
        claims.release(&lock).await?;
        let (fix, why) = match found {
            Ok(fix) => (Some(fix), String::new()),
            Err(Failure::Refused(why)) => (None, why),
            Err(Failure::Error(error)) => return Err(error),
        };
        let wait = Wait {
            repo: self.patient.repo.as_str().to_owned(),
            number: self.patient.number,
            base: case.base,
            installation: self.installation.to_owned(),
            head: case.head,
            run_id: self.run_id.to_owned(),
            rule: self.rule.clone(),
            checks,
            since: Utc::now(),
            asked: fix.is_none(),
        };
        self.patient.notes().save_wait(&wait).await?;
        Ok(match fix {
            Some(fix) => {
                Answer::Done(json!({"status": Status::Waiting, "number": fix.number, "url": fix.url, "reason": null}))
            }
            None => person(&why),
        })
    }

    async fn find_or_open(&self, case: &Case, checks: &[Name]) -> Result<Fix, Failure> {
        let (repo, notes) = (self.patient.repo, self.patient.notes());
        let known: Option<Fix> = notes.read(&fix_key(repo.as_str(), &case.base)).await?;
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
            run_id: self.run_id.to_owned(),
            rule: self.rule.clone(),
            checks: checks.to_vec(),
            diagnosis: quoted(&self.diagnosis),
            start,
            opened: Utc::now(),
            attempts: 0,
            last_run: None,
            merged: None,
        };
        let found = open.iter().find(ours);
        if let (Some(pr), Some(known)) = (found, &known) {
            if pr["number"].as_u64() == Some(known.number) {
                return Ok(known.clone());
            }
        }
        let fix = match found {
            // Carrier stopped between opening it and writing that down.
            Some(pr) => fix(pr, String::new()),
            None => {
                self.check_branch(case, &open).await?;
                let (pr, start) = self.open(case, checks).await?;
                fix(&pr, start)
            }
        };
        notes.save_fix(&fix).await?;
        Ok(fix)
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
        let once = key("base-fix", repo, &case.tip);
        if !claims.claim(&once, super::notes::KEEP).await? {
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
        if opened.is_err() {
            // Nothing was opened, so it does not count.
            for name in slot.iter().chain([&once]) {
                claims.release(name).await?;
            }
        }
        opened
    }

    async fn writer(&self, needs: &Needs) -> Result<Installation, Failure> {
        let Patient { github, client, repo, .. } = self.patient;
        github.writer(None, client, repo, needs).await?.map_err(Failure::Refused)
    }

    async fn create(&self, case: &Case, checks: &[Name]) -> Result<(Value, String), Failure> {
        let repo: &Repo = self.patient.repo;
        let files = self.writer(&Needs::FILES).await?;
        let pulls = self.writer(&Needs::REVIEW).await?;
        let tree = files.tree_id(repo, &case.tip).await?;
        let message = format!("Start the repair of {}\n\nWithout changes: they follow.", case.base);
        let commit = files.create_commit(repo, &message, &tree, &[&case.tip]).await?;
        let branch = format!("{BRANCH}{}-{}", case.tip.get(..8).unwrap_or(&case.tip), Utc::now().timestamp());
        files.create_branch(repo, &branch, &commit).await?;
        let pull = NewPull {
            title: format!("Fix the failing checks of {}", case.base),
            head: branch,
            base: case.base.clone(),
            body: self.body(case, checks),
            draft: false,
        };
        let pr = pulls.create_pull(repo, &pull).await?;
        tracing::info!(repo = repo.as_str(), base = case.base, number = %pr["number"], "GitHub: opened a base repair");
        Ok((pr, commit))
    }

    fn body(&self, case: &Case, checks: &[Name]) -> String {
        let names: Vec<String> =
            checks.iter().map(|check| format!("- {}", check.name.replace(['`', '@'], ""))).collect();
        let found = match quoted(&self.diagnosis) {
            text if text.is_empty() => String::new(),
            text => format!("What an agent found out about it:\n\n```\n{text}\n```\n\n"),
        };
        format!(
            "These checks fail on `{base}` at {tip}, whatever a pull request changes:\n\n{names}\n\n{found}carrier \
             repairs that here. The first commit is empty; the changes follow within some minutes, and another agent \
             validates them.\n\nWhen the label `carrier-approved` is there, a person merges this pull request, unless \
             the merge workflow of this repository has `BASE_FIXES` set. The pull requests that wait for it, such as \
             #{number}, continue by themselves afterwards. Close this one if you fix `{base}` in another way.",
            base = case.base,
            tip = case.tip,
            names = names.join("\n"),
            number = self.patient.number,
        )
    }
}

fn person(reason: &str) -> Answer {
    Answer::Done(json!({"status": Status::Person, "number": null, "url": null, "reason": reason}))
}

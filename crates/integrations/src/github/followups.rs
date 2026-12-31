//! What a run leaves to be done about its pull request.
//!
//! While a run works on a pull request, no second one is started. An event that
//! came in the meantime is kept here for rules with `catch_up`, unless the run
//! takes what it said into account itself, and gets its run when that one is
//! over. A review that found
//! no problem but had to wait for the checks is kept as well: the approval
//! follows when they are green, without asking an agent again. The job
//! `github.reconcile` looks after both.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::WorkflowRef;
use carrier_core::ports::{KeyValueStore, Suspension};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_steps::{EffectKey, Effects};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::api::Repo;
use super::apps::Needs;
use super::events::{EventKind, GitHubEvent};
use super::limits::{Place, Use};
use super::merge;
use super::policy::{GitHubPolicy, Rule};
use super::readiness::{self, Look, Question};
use super::reviews::{self, Pull, Review, Submitted, Verdict};
use super::router::{Outcome, Router};

const NAMESPACE: &str = "github_followups";
/// Older work is no longer worth doing unasked.
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
const MISSED: &str = "missed:";
const HELD: &str = "held:";

/// An event that had to wait for the run in its key.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Missed {
    rule: String,
    event: EventKind,
    action: String,
    delivery_id: String,
    installation: String,
    sender: String,
    repo: String,
    number: u64,
    head: String,
    base: String,
    retargeted: Option<String>,
}

/// An approval that waits for the checks of exactly this commit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Held {
    /// Whose run it was; empty when somebody started it by hand.
    pub rule: String,
    /// The additional App that approves; `None`: the main one.
    #[serde(default)]
    pub app: Option<String>,
    /// The workflow that chose it; none in older notes.
    #[serde(default)]
    pub workflow: Option<WorkflowRef>,
    pub repo: String,
    pub number: u64,
    pub installation: String,
    pub run_id: String,
    pub head: String,
    pub base: String,
    pub text: String,
}

#[derive(Default)]
pub(super) struct Counts {
    pub started: u64,
    pub approved: u64,
    pub errors: u64,
}

/// What became of one of them.
enum End {
    Done,
    /// It is not wanted any more.
    Void,
    /// Look again in the next pass.
    Wait,
}

/// The notes.
pub(super) struct Followups(Arc<dyn KeyValueStore>);

fn missed_key(run_id: &str) -> String {
    format!("{MISSED}{run_id}")
}

fn held_key(repo: &Repo, number: u64) -> String {
    format!("{HELD}{}:{number}", repo.as_str().to_lowercase())
}

impl Followups {
    pub fn new(store: Arc<dyn KeyValueStore>) -> Self {
        Self(store)
    }

    async fn read<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let Some(value) = self.0.get(NAMESPACE, key).await? else { return Ok(None) };
        serde_json::from_value(value).map(Some).map_err(|e| Error::internal(format!("{key} cannot be read: {e}")))
    }

    async fn write(&self, key: &str, note: Value) -> Result<()> {
        self.0.set(NAMESPACE, key, note, Some(KEEP)).await
    }

    async fn forget(&self, key: &str) -> Result<()> {
        self.0.delete(NAMESPACE, key).await.map(drop)
    }

    /// `event` starts nothing because the run `run_id` is at work.
    pub async fn miss(&self, run_id: &str, rule: &Rule, event: &GitHubEvent) -> Result<()> {
        let missed = Missed {
            rule: rule.name.clone(),
            event: event.event,
            action: event.action.clone(),
            delivery_id: event.delivery_id.clone(),
            installation: event.installation_id.clone(),
            sender: event.sender.clone(),
            repo: event.repo.clone(),
            number: event.pr_number.unwrap_or_default(),
            head: event.sha.clone(),
            base: event.base_branch.clone(),
            retargeted: event.retargeted.clone(),
        };
        self.write(&missed_key(run_id), json!(missed)).await
    }

    /// The run `run_id` gave its review for this commit and base branch, so
    /// nothing is missing for them.
    pub async fn reviewed(&self, run_id: &str, head: &str, base: &str) -> Result<()> {
        let key = missed_key(run_id);
        let missed: Option<Missed> = self.read(&key).await?;
        if missed.is_some_and(|m| m.head.eq_ignore_ascii_case(head) && m.base == base) {
            self.forget(&key).await?;
        }
        Ok(())
    }

    pub async fn hold(&self, held: &Held) -> Result<()> {
        self.write(&held_key(&Repo::parse(&held.repo)?, held.number), json!(held)).await
    }

    /// A later review decides about the pull request.
    pub async fn let_go(&self, repo: &Repo, number: u64) -> Result<()> {
        self.forget(&held_key(repo, number)).await
    }
}

/// One pass over everything that was left.
pub(super) async fn run(router: &Router, policy: &GitHubPolicy) -> Result<Counts> {
    let notes = router.github.followups();
    let mut counts = Counts::default();
    for key in notes.0.keys(NAMESPACE).await? {
        let missed = key.strip_prefix(MISSED);
        let looked = match missed {
            Some(run_id) => catch_up(router, policy, &notes, run_id).await,
            None => approve(router, policy, &notes, &key).await,
        };
        match looked {
            Ok(End::Wait) => continue,
            Ok(End::Void) => {}
            Ok(End::Done) => *if missed.is_some() { &mut counts.started } else { &mut counts.approved } += 1,
            Err(error) => {
                counts.errors += 1;
                tracing::warn!(key, %error, "github.reconcile: left for the next pass");
                continue;
            }
        }
        notes.forget(&key).await?;
    }
    Ok(counts)
}

/// Start the run an event did not get, for the pull request as it is now.
async fn catch_up(router: &Router, policy: &GitHubPolicy, notes: &Followups, run_id: &str) -> Result<End> {
    if router.runs.get(run_id).await?.is_some_and(|run| !run.status.is_terminal()) {
        return Ok(End::Wait);
    }
    let Some(missed): Option<Missed> = notes.read(&missed_key(run_id)).await? else { return Ok(End::Void) };
    let Some(rule) = policy.rules.iter().find(|rule| rule.name == missed.rule) else { return Ok(End::Void) };
    let repo = Repo::parse(&missed.repo)?;
    let client = router.github.client_for(&missed.installation, repo.as_str()).await?;
    let mut event = GitHubEvent::new(missed.event, repo.as_str());
    event.set_pull_request(&client.pull(&repo, missed.number).await?);
    merge::enrich(&client, &repo, &mut event, policy).await;
    event.branch = event.head_branch.clone();
    event.action = missed.action;
    event.delivery_id = missed.delivery_id;
    event.installation_id = missed.installation;
    event.sender = missed.sender;
    // A later push has no such mark, and does not need it.
    event.retargeted = missed.retargeted.filter(|_| event.sha == missed.head && event.base_branch == missed.base);
    if event.pr_state != "open" || !rule.matches(&event) || policy.yields(rule, &event) {
        return Ok(End::Void);
    }
    if router.has_run(rule, &event).await? {
        // Whatever is at work now began after the event.
        return Ok(End::Void);
    }
    match router.start(rule, &event).await? {
        Outcome::Workflow { run: Ok(run), .. } => {
            tracing::info!(repo = event.repo, number = missed.number, run, "github.reconcile: started a missed run");
            Ok(End::Done)
        }
        _ => Ok(End::Wait),
    }
}

/// Give the approval in `key` if nothing is in its way any more.
async fn approve(router: &Router, policy: &GitHubPolicy, notes: &Followups, key: &str) -> Result<End> {
    let Some(held): Option<Held> = notes.read(key).await? else { return Ok(End::Void) };
    // Whoever switched the reviews off wants no approvals either.
    let wanted = |rule: &Rule| rule.enabled && rule.name == held.rule && rule.is_for(&held.repo);
    if !held.rule.is_empty() && !policy.rules.iter().any(wanted) {
        return Ok(End::Void);
    }
    let github = &router.github;
    let repo = Repo::parse(&held.repo)?;
    let client = github.client_for(&held.installation, repo.as_str()).await?;
    let own_slug = router.own_slug().await;
    let question = Question {
        expected_head: Some(&held.head),
        expected_base: Some(&held.base),
        wait_for_checks: true,
        research_in: &[],
        own_slug: &own_slug,
    };
    match readiness::look(&client, &repo, held.number, &question).await? {
        Look::Over(_) => return Ok(End::Void),
        Look::Wait(_) => return Ok(End::Wait),
        Look::Done(answer) if !answer.is_about(&held.head, &held.base) => return Ok(End::Void),
        Look::Done(answer) if !answer.is_ready() => return Ok(End::Wait),
        Look::Done(_) => {}
    }
    // Its limits as they are now, not when the review was written.
    let place = Place::Review { number: held.number, base: &held.base };
    let app = held.app.as_deref().map(|app| Use { app, workflow: held.workflow.as_ref(), place });
    let writer = github.writer(app, &client, &repo, &Needs::REVIEW).await??;
    let pull = Pull { client: &writer, repo: &repo, number: held.number };
    let review = Review { verdict: Verdict::Approve, head: &held.head, base: &held.base, text: &held.text };
    // A pass that died after the approval is not to repeat it.
    let at =
        Suspension { run_id: &held.run_id, step_id: key, visit: 0, token: 0, replayed: true, state: &Object::new() };
    let effects = Effects::new(Arc::clone(&notes.0));
    match reviews::submit(&pull, &review, (&effects, &EffectKey::at(at, "approval"))).await? {
        Submitted::Done(result) if result["approved"] == true => {
            tracing::info!(repo = held.repo, number = held.number, "github.reconcile: approved, the checks are green");
            Ok(End::Done)
        }
        _ => Ok(End::Void),
    }
}

#[cfg(test)]
#[path = "followups_tests.rs"]
mod tests;

//! From a verified webhook delivery to runs and merges.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::RunStatus;
use carrier_core::ports::{RunStarter, RunStore, StartRun};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::Utc;
use serde::Serialize;

use super::api::{Installation, Repo};
use super::base::may_be_base_fix;
use super::events::{events, EventKind, GitHubEvent};
use super::forks::may_be_fork_update;
use super::gate::{self, Gate};
use super::merge::{self, Merge};
use super::policy::{Dedupe, GitHubPolicy, Rule, RuleAction};
use super::settings::GitHub;
use crate::shared::json::text;

/// Deduplication windows.
#[derive(Debug, Clone, Copy)]
pub struct RouterConfig {
    /// How long a delivery id is remembered.
    pub delivery_window: Duration,
    /// A rule's `dedup_window_seconds` unless it names its own.
    pub dedup_window: Duration,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self { delivery_window: Duration::from_secs(3 * 24 * 3600), dedup_window: Duration::from_secs(3600) }
    }
}

/// Answer to GitHub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Accepted {
    /// This delivery was handled before.
    Duplicate,
    /// Answer to `ping`.
    Pong,
    /// A connected installation was updated.
    Synced {
        /// What happened to it.
        result: String,
    },
    /// Nothing to do.
    Ignored {
        /// Why.
        reason: String,
    },
    /// Being routed in the background.
    Accepted {
        /// Number of events in the delivery.
        subjects: usize,
    },
}

/// What a rule did with an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// No rule matched.
    Unmatched,
    /// A `workflow` rule decided.
    Workflow {
        /// The rule.
        rule: String,
        /// The run it started, or why it did not.
        run: Result<String, String>,
    },
    /// An `auto_merge` rule decided.
    Merge {
        /// The rule.
        rule: String,
        /// The merged commit, or why it was not merged.
        merged: Result<String, String>,
    },
}

/// Verified work of one delivery.
#[derive(Debug)]
pub(super) enum Decision {
    Answer(Accepted),
    Route { installation: u64, events: Vec<GitHubEvent> },
}

/// `{repo}:{pr}:{sha}`: names a pull request's head for `dedupe: pr_head`.
pub(super) fn head_key(repo: &str, number: u64, sha: &str) -> String {
    format!("{repo}:{number}:{sha}")
}

/// Names a further attempt for the head `key` names; the first has the number 0
/// and the key itself.
pub(super) fn attempt_key(key: &str, attempt: u64) -> String {
    if attempt == 0 {
        key.to_owned()
    } else {
        format!("{key}:retry{attempt}")
    }
}

const CONFLICT: &str = ":conflict-";

/// Names the work on a conflict of the head `head` names with the commit `base`
/// of its base branch.
pub(super) fn conflict_key(head: &str, base: &str) -> String {
    format!("{head}{CONFLICT}{base}")
}

pub(super) fn is_conflict_key(key: &str) -> bool {
    key.contains(CONFLICT)
}

/// How far the work an event is about is, for a `dedupe: pr_head` rule.
pub(super) enum Standing {
    Open,
    /// It had its run.
    Decided,
    /// This run works on the pull request.
    Busy(String),
}

/// The pull request (`{repo}:{pr}`) and the head a run's key names, whatever
/// the run was started for.
pub(super) fn split_key(key: &str) -> Option<(&str, &str)> {
    let mut colons = key.match_indices(':').map(|(at, _)| at).skip(1);
    let pull = colons.next()?;
    Some((&key[..pull], &key[..colons.next().unwrap_or(key.len())]))
}

/// How often a head whose runs are all cancelled is tried again.
const AFTER_CANCEL: u64 = 3;

/// Routes deliveries by the policy.
pub struct Router {
    pub(super) github: Arc<GitHub>,
    pub(super) runs: Arc<dyn RunStore>,
    pub(super) starter: Arc<dyn RunStarter>,
    config: RouterConfig,
}

impl Router {
    /// A router; one per process.
    pub fn new(
        github: Arc<GitHub>,
        runs: Arc<dyn RunStore>,
        starter: Arc<dyn RunStarter>,
        config: RouterConfig,
    ) -> Self {
        Self { github, runs, starter, config }
    }

    /// Handle one delivery whose signature was verified. Routing goes on in the
    /// background, so GitHub has its answer at once; what a crash loses there
    /// the `github.wait_checks` job finds again.
    pub async fn accept(self: &Arc<Self>, event: &str, delivery: Option<&str>, payload: &Value) -> Result<Accepted> {
        match self.receive(event, delivery, payload).await? {
            Decision::Answer(answer) => Ok(answer),
            Decision::Route { installation, events } => {
                let subjects = events.len();
                let router = Arc::clone(self);
                tokio::spawn(async move {
                    match router.route(installation, events).await {
                        Ok(outcomes) => tracing::info!(installation, ?outcomes, "GitHub delivery routed"),
                        Err(error) => tracing::error!(installation, %error, "routing a GitHub delivery failed"),
                    }
                });
                Ok(Accepted::Accepted { subjects })
            }
        }
    }

    pub(super) async fn receive(&self, event: &str, delivery: Option<&str>, payload: &Value) -> Result<Decision> {
        let key = delivery.filter(|d| !d.is_empty()).map(|d| format!("delivery:{d}"));
        if let Some(key) = &key {
            if !self.github.claims.claim(key, self.config.delivery_window).await? {
                return Ok(Decision::Answer(Accepted::Duplicate));
            }
        }
        let decision = self.decide(event, delivery.unwrap_or_default(), payload).await;
        if let (Err(_), Some(key)) = (&decision, &key) {
            // Let GitHub's redelivery try again.
            self.github.claims.release(key).await?;
        }
        decision
    }

    async fn decide(&self, event: &str, delivery: &str, payload: &Value) -> Result<Decision> {
        let ignored = |reason: String| Ok(Decision::Answer(Accepted::Ignored { reason }));
        match event {
            "ping" => return Ok(Decision::Answer(Accepted::Pong)),
            "installation" | "installation_repositories" => {
                let result = self.github.sync_installation(event, payload).await?;
                return Ok(Decision::Answer(Accepted::Synced { result }));
            }
            _ => {}
        }
        let Some(kind) = EventKind::parse(event) else { return ignored(format!("event '{event}' is not handled")) };
        let installation = payload["installation"]["id"].as_u64().unwrap_or_default();
        if self.github.installation(installation).await?.is_none_or(|i| i.details.suspended) {
            return ignored("installation not connected to carrier".into());
        }
        let mut events = events(kind, payload, delivery);
        if kind.is_issue() && !events.is_empty() {
            // Loop protection: what carrier's App wrote never starts anything.
            let config = self.github.config().await?;
            events.retain(|e| config.as_ref().is_none_or(|c| !e.is_own(&c.app_id, &c.app_slug)));
            if events.is_empty() {
                return ignored("caused by carrier's own GitHub App".into());
            }
        }
        if events.is_empty() {
            return ignored("nothing to route".into());
        }
        Ok(Decision::Route { installation, events })
    }

    pub(super) async fn route(&self, installation: u64, events: Vec<GitHubEvent>) -> Result<Vec<Outcome>> {
        let policy = self.github.policy().await?;
        if policy.rules.is_empty() {
            return Ok(vec![Outcome::Unmatched; events.len()]);
        }
        let client = self.github.client(installation).await?;
        let mut outcomes = Vec::with_capacity(events.len());
        for mut event in events {
            let repo = Repo::parse(&event.repo)?;
            if policy.needs_pull_request() || may_be_base_fix(&event) || may_be_fork_update(&event) {
                merge::enrich(&client, &repo, &mut event, &policy).await;
            }
            // Reconciling makes up for it; the rules are not to wait for that.
            if let Err(error) = self.drop_cards(&client, &repo, &policy, &mut event).await {
                tracing::warn!(repo = event.repo, pr = event.pr_number, %error, "could not withdraw outdated requests");
            }
            outcomes.push(self.apply(&client, &repo, &policy, &event).await?);
            outcomes.extend(self.resume(&client, &repo, &policy, &event).await?);
        }
        Ok(outcomes)
    }

    async fn apply(
        &self,
        client: &Installation,
        repo: &Repo,
        policy: &GitHubPolicy,
        event: &GitHubEvent,
    ) -> Result<Outcome> {
        let mut last = Outcome::Unmatched;
        for rule in policy.matching(event) {
            let name = rule.name.clone();
            if rule.action == RuleAction::AutoMerge {
                let Some(number) = event.pr_number else {
                    return Ok(Outcome::Merge { rule: name, merged: Err("not about a pull request".into()) });
                };
                let merged = match merge::auto_merge(client, repo, number, policy).await? {
                    Merge::Merged { sha, .. } => Ok(sha),
                    Merge::Pending(why) | Merge::Refused(why) => Err(why),
                };
                return Ok(Outcome::Merge { rule: name, merged });
            }
            let refused = |why: &str| Outcome::Workflow { rule: name.clone(), run: Err(why.to_owned()) };
            match self.standing(rule, event).await? {
                Standing::Open => {}
                Standing::Decided => return Ok(refused("duplicate")),
                Standing::Busy(run_id) => {
                    if rule.catch_up {
                        self.github.followups().miss(&run_id, rule, event).await?;
                    }
                    return Ok(refused("duplicate"));
                }
            }
            let (outcome, is_decided) =
                self.start_if_ready(client, repo, rule, event, rule.wait_for_all_checks).await?;
            last = outcome;
            if is_decided {
                break;
            }
        }
        Ok(last)
    }

    /// Start the rule's workflow, with `asks_checks` only when all checks are
    /// done and one has a conclusion the rule is about. `false`: none has, and
    /// the next rule decides.
    pub(super) async fn start_if_ready(
        &self,
        client: &Installation,
        repo: &Repo,
        rule: &Rule,
        event: &GitHubEvent,
        asks_checks: bool,
    ) -> Result<(Outcome, bool)> {
        if !asks_checks {
            return Ok((self.start(rule, event).await?, true));
        }
        let refused = |why: &str| Outcome::Workflow { rule: rule.name.clone(), run: Err(why.to_owned()) };
        if event.sha.is_empty() {
            return Ok((refused("no sha for wait_for_all_checks"), true));
        }
        match gate::check(client, rule, &self.own_slug().await, repo, &event.sha).await {
            Gate::Open(runs) => {
                let event = GitHubEvent { all_check_runs: Some(runs), ..event.clone() };
                Ok((self.start(rule, &event).await?, true))
            }
            closed => Ok((refused(closed.reason().unwrap_or_default()), closed != Gate::OtherConclusion)),
        }
    }

    pub(super) async fn own_slug(&self) -> String {
        self.github.config().await.ok().flatten().map(|c| c.app_slug.clone()).unwrap_or_default()
    }

    /// Whether a `dedupe: pr_head` rule may not start a run for this head: it
    /// had one, or an unfinished one works on the pull request. Asked before any
    /// API call.
    pub(super) async fn has_run(&self, rule: &Rule, event: &GitHubEvent) -> Result<bool> {
        Ok(!matches!(self.standing(rule, event).await?, Standing::Open))
    }

    pub(super) async fn standing(&self, rule: &Rule, event: &GitHubEvent) -> Result<Standing> {
        let Some(key) = self.work_key(rule, event).await? else { return Ok(Standing::Open) };
        if self.free_key(&rule.workflow_id, &key).await?.is_none() {
            return Ok(Standing::Decided);
        }
        let prefix = head_key(&event.repo, event.pr_number.unwrap_or_default(), "");
        let active = self.runs.find_active_by_dedup_prefix(&rule.workflow_id, &prefix).await?;
        Ok(active.map_or(Standing::Open, |run| Standing::Busy(run.id)))
    }

    /// Names what `event` gives a `dedupe: pr_head` rule to do; `None`: it is no
    /// such rule, or not about the head of a pull request. A new base branch is
    /// new work on the same head.
    async fn work_key(&self, rule: &Rule, event: &GitHubEvent) -> Result<Option<String>> {
        let number = event.pr_number.filter(|_| rule.dedupe == Dedupe::PrHead && !event.sha.is_empty());
        let Some(number) = number else { return Ok(None) };
        let head = self.current(&rule.workflow_id, &head_key(&event.repo, number, &event.sha)).await?;
        Ok(Some(match &event.retargeted {
            Some(base) => format!("{head}:onto-{base}"),
            None => head,
        }))
    }

    /// The dedup key for a new run for the head `key` names; `None` when the
    /// head is dealt with. Only cancelled runs leave it open: they ended before
    /// the work was done and nobody else repeats them. A completed run has
    /// decided, and `github.reconcile` repeats failed ones.
    pub(super) async fn free_key(&self, workflow_id: &str, key: &str) -> Result<Option<String>> {
        for attempt in 0..=AFTER_CANCEL {
            let key = attempt_key(key, attempt);
            match self.runs.find_by_dedup_key(workflow_id, &key).await? {
                None => return Ok(Some(key)),
                Some(run) if run.status == RunStatus::Cancelled => {}
                Some(_) => return Ok(None),
            }
        }
        Ok(None)
    }

    /// Start the rule's workflow unless it did for the same thing already.
    pub(super) async fn start(&self, rule: &Rule, event: &GitHubEvent) -> Result<Outcome> {
        let outcome = |run| Ok(Outcome::Workflow { rule: rule.name.clone(), run });
        let numbers = [event.pr_number, event.issue_number];
        let target = numbers.into_iter().flatten().next().map(|n| n.to_string());
        let target = target.or_else(|| Some(event.branch.clone()).filter(|b| !b.is_empty()));
        let target = target.or_else(|| event.alert_number.map(|n| n.to_string())).unwrap_or_else(|| "-".into());
        let head = match self.work_key(rule, event).await? {
            Some(key) => match self.free_key(&rule.workflow_id, &key).await? {
                Some(key) => Some(key),
                None => return outcome(Err("duplicate".into())),
            },
            None => None,
        };

        // Per pull request and commit; per issue, so `opened` and `labeled` of
        // one new issue start one run; per comment.
        let version = match event.comment_id {
            Some(id) if event.sha.is_empty() => format!("c{id}"),
            _ => event.sha.clone(),
        };
        let claim = format!("rule:{}:{}:{target}:{version}", rule.name, event.repo);
        let window = rule.dedup_window_seconds.map(|s| Duration::from_secs(u64::try_from(s).unwrap_or_default()));
        let window = window.unwrap_or(self.config.dedup_window);
        // The run store refuses a second run of a head for good; no claim needed.
        let claimed = head.is_none() && !window.is_zero();
        if claimed && !self.github.claims.claim(&claim, window).await? {
            return outcome(Err("duplicate".into()));
        }
        let delivery = Some(&event.delivery_id).filter(|d| !d.is_empty());
        let mut info = json!({
            "source": "github",
            "event": event.event,
            "action": event.action,
            "delivery_id": event.delivery_id,
            "rule": rule.name,
            "triggered_at": Utc::now().to_rfc3339(),
        });
        if let Some(removed) = &event.unlabeled {
            info["label_removed"] = json!(removed.label);
        }
        let request = StartRun {
            workflow_id: rule.workflow_id.clone(),
            user_request: event.request_text(),
            state: Object::from_iter([
                ("trigger_payload".to_owned(), event.to_object().into()),
                ("trigger_info".to_owned(), info),
            ]),
            parent_run_id: None,
            trigger_message_id: delivery.map(|d| format!("github/{d}/{}/{target}", rule.name)),
            pr_head_dedup_key: head,
            ..StartRun::default()
        };
        match self.starter.start(request).await {
            Ok(run) => outcome(Ok(run)),
            Err(error) => {
                if !matches!(error, Error::Conflict(_)) {
                    tracing::error!(rule = rule.name, workflow = rule.workflow_id, %error, "starting a run failed");
                }
                if claimed {
                    self.github.claims.release(&claim).await?;
                }
                outcome(Err("not started".into()))
            }
        }
    }
}

/// The pull request a run was started for: repository, number, installation.
pub(super) fn trigger_pull(trigger: &Value) -> Option<(Repo, u64, String)> {
    let repo = Repo::parse(&text(&trigger["repo"])).ok()?;
    let number = text(&trigger["pr_number"]).trim().parse().ok()?;
    Some((repo, number, text(&trigger["installation_id"])))
}

#[cfg(test)]
#[path = "router_tests.rs"]
mod tests;

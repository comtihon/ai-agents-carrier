//! A person takes a label away that kept rules from a pull request: they work
//! on it again, although its head commit had its run and whatever counts
//! automatic attempts for it is used up.
//!
//! A note names the head anew for a rule's workflow ([`Router::current`]), and
//! so everything that is remembered per head begins afresh. Only a removal by a
//! person writes one: the labels carrier and other bots remove start nothing,
//! or a workflow that removes its own would start itself.

use std::time::Duration;

use carrier_core::Result;

use super::api::{Installation, Repo};
use super::events::GitHubEvent;
use super::policy::{contains, Dedupe, GitHubPolicy, Rule, RuleAction};
use super::reconcile::REMEMBER;
use super::router::{head_key, Outcome, Router};
use super::stale::as_event_of;

/// Longer than it takes to look at the checks; only a crash leaves it behind.
const LOCK: Duration = Duration::from_secs(60);

fn note_key(workflow_id: &str, head: &str) -> String {
    format!("again:{workflow_id}:{head}")
}

fn lock_key(rule: &Rule, pull: &str) -> String {
    format!("unlabeled:{}:{pull}", rule.workflow_id)
}

impl Router {
    /// What the head `head` names is called for the workflow now: another name
    /// since a person last gave the pull request back to it.
    pub(super) async fn current(&self, workflow_id: &str, head: &str) -> Result<String> {
        let since = self.github.claims.noted(&note_key(workflow_id, head)).await?;
        Ok(since.map_or_else(|| head.to_owned(), |at| format!("{head}:again-{at}")))
    }

    /// Start what the label kept away, as if what the rules wait for had just
    /// happened. A rule in front of them that decides about such events still
    /// does. Checks that are not done yet start the run when they are.
    pub(super) async fn resume(
        &self,
        client: &Installation,
        repo: &Repo,
        policy: &GitHubPolicy,
        event: &GitHubEvent,
    ) -> Result<Vec<Outcome>> {
        let is_open = event.pr_state == "open" && !event.sha.is_empty();
        let Some(removed) = event.unlabeled.as_ref().filter(|_| is_open) else { return Ok(Vec::new()) };
        let was_kept_away = |rule: &Rule| {
            rule.action == RuleAction::Workflow
                && rule.dedupe == Dedupe::PrHead
                && contains(&rule.exclude_labels, &removed.label)
        };
        let mut occasions: Vec<GitHubEvent> = Vec::new();
        for rule in policy.rules.iter().filter(|rule| rule.enabled && was_kept_away(rule)) {
            let occasion = as_event_of(rule, event);
            if !occasions.contains(&occasion) {
                occasions.push(occasion);
            }
        }
        let pull = head_key(&event.repo, event.pr_number.unwrap_or_default(), "");
        let mut freed: Vec<&Rule> = Vec::new();
        let mut outcomes = Vec::new();
        for occasion in &occasions {
            let is_about = |rule: &&Rule| {
                (rule.matches(occasion) || was_kept_away(rule) && rule.matches_but_for_checks(occasion))
                    && !policy.yields(rule, occasion)
            };
            for rule in policy.rules.iter().filter(is_about) {
                if !was_kept_away(rule) {
                    break;
                }
                if !freed.iter().any(|other| other.workflow_id == rule.workflow_id) {
                    if !self.free(rule, &pull, event, &removed.at).await? {
                        outcomes.push(Outcome::Workflow { rule: rule.name.clone(), run: Err("duplicate".into()) });
                        break;
                    }
                    freed.push(rule);
                }
                // GitHub runs no checks on a conflict.
                let is_conflict = event.pr_conflicts && (rule.on_conflict || rule.restart_on_conflict);
                let asks_checks = !is_conflict && (rule.wait_for_all_checks || !rule.conclusions.is_empty());
                let (outcome, is_decided) = self.start_if_ready(client, repo, rule, occasion, asks_checks).await?;
                outcomes.push(outcome);
                if is_decided {
                    break;
                }
            }
        }
        for rule in freed {
            self.github.claims.release(&lock_key(rule, &pull)).await?;
        }
        Ok(outcomes)
    }

    /// Name the head anew for the rule's workflow, unless a run works on the
    /// pull request or this removal, or a later one, did it before. The caller
    /// releases the lock: two labels removed at once are two events.
    async fn free(&self, rule: &Rule, pull: &str, event: &GitHubEvent, at: &str) -> Result<bool> {
        let claims = &self.github.claims;
        let lock = lock_key(rule, pull);
        if !claims.claim(&lock, LOCK).await? {
            return Ok(false);
        }
        let note = note_key(&rule.workflow_id, &format!("{pull}{}", event.sha));
        let busy = match self.runs.find_active_by_dedup_prefix(&rule.workflow_id, pull).await? {
            Some(run) => !self.begins_again(&run.id).await?,
            None => false,
        };
        if busy || claims.noted(&note).await?.is_some_and(|last| last.as_str() >= at) {
            claims.release(&lock).await?;
            return Ok(false);
        }
        claims.note(&note, at, REMEMBER).await?;
        Ok(true)
    }
}

#[cfg(test)]
#[path = "unlabeled_tests.rs"]
mod tests;

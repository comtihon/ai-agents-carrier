//! Requests to a person that are out of date.
//!
//! A run that is stuck waits for a person, and while it waits no other run
//! starts for its pull request. When that is closed, or gets a commit the
//! request does not know, there is nothing left to agree to: the run is
//! cancelled, and the new commit gets a run of its own. The label the workflow
//! set with the request (`label` of the card) goes, too: rules leave pull
//! requests with it alone.

use carrier_core::model::RunStatus;
use carrier_core::ports::RunFilter;
use carrier_core::{Object, Result, Value};

use super::api::{Installation, Repo};
use super::events::GitHubEvent;
use super::policy::{Dedupe, GitHubPolicy};
use super::pull_guard::{state_of, PullState};
use super::router::{head_key, trigger_pull, Router};
use crate::shared::json::{items, text};

/// Waiting runs looked at per pass and rule.
const LIMIT: u32 = 100;

/// Whether `card`, what a run shows a person, asks how to go on.
fn is_stuck(card: &Object) -> bool {
    let decisions = card.get("decisions").map(items).unwrap_or_default();
    card.get("type").is_some_and(|kind| kind == "stuck") || decisions.iter().any(|open| open["kind"] == "stuck")
}

/// Why nobody has to answer `card` any more, and whether the work goes on
/// with a new commit.
fn outdated(card: &Object, pr: &Value, repo: &Repo, number: u64) -> Option<(String, bool)> {
    if let PullState::Over(reason) = state_of(pr, repo, number) {
        return Some((reason, false));
    }
    let known = card.get("head_sha").map(text).filter(|sha| !sha.is_empty())?;
    let head = text(&pr["head"]["sha"]);
    (!head.is_empty() && head != known)
        .then(|| (format!("PR #{number} in {} has a new commit, so this request is out of date", repo.as_str()), true))
}

impl Router {
    /// Cancel the runs that wait for an answer `event` makes pointless. The
    /// label of their request is gone from `event`, too, before rules see it.
    pub(super) async fn drop_cards(
        &self,
        client: &Installation,
        repo: &Repo,
        policy: &GitHubPolicy,
        event: &mut GitHubEvent,
    ) -> Result<()> {
        let Some(number) = event.pr_number.filter(|_| matches!(event.action.as_str(), "closed" | "synchronize")) else {
            return Ok(());
        };
        let pull = head_key(&event.repo, number, "");
        for workflow_id in workflows(policy) {
            if let Some(run) = self.runs.find_active_by_dedup_prefix(workflow_id, &pull).await? {
                let (_, label) = self.drop_card(client, repo, number, &run.id).await?;
                event.labels.retain(|set| label.as_ref().is_none_or(|label| !set.eq_ignore_ascii_case(label)));
            }
        }
        Ok(())
    }

    /// Whether the request was withdrawn, and the label taken away with it.
    async fn drop_card(
        &self,
        client: &Installation,
        repo: &Repo,
        number: u64,
        run_id: &str,
    ) -> Result<(bool, Option<String>)> {
        let Some(card) = self.starter.card(run_id).await?.filter(is_stuck) else { return Ok((false, None)) };
        // Events overtake each other, and the run's own commit causes one, too.
        let pr = client.pull(repo, number).await?;
        let Some((reason, goes_on)) = outdated(&card, &pr, repo, number) else { return Ok((false, None)) };
        let label = card.get("label").map(text).filter(|label| goes_on && !label.is_empty());
        // First: once the run is over nothing would look at the label again.
        if let Some(label) = &label {
            client.remove_label(repo, number, label).await?;
        }
        Ok((self.starter.withdraw(run_id, &reason).await?, label))
    }

    /// Whether the run waits for a person to say how it goes on.
    pub(super) async fn asks_how_to_go_on(&self, run_id: &str) -> Result<bool> {
        Ok(self.starter.card(run_id).await?.as_ref().is_some_and(is_stuck))
    }

    /// A person wants the work on the pull request to begin again: that
    /// answers a request, too. `false`: something else is going on.
    pub(super) async fn begins_again(&self, run_id: &str) -> Result<bool> {
        match self.starter.card(run_id).await?.filter(is_stuck) {
            Some(_) => self.starter.withdraw(run_id, "somebody removed the label, so the work begins again").await,
            None => Ok(false),
        }
    }

    /// [`Self::drop_cards`] for events that never arrived.
    pub(super) async fn drop_old_cards(&self, policy: &GitHubPolicy) -> Result<u64> {
        let mut dropped = 0;
        for workflow_id in workflows(policy) {
            let filter = RunFilter {
                workflow_ids: Some(vec![workflow_id.to_owned()]),
                statuses: vec![RunStatus::WaitingApproval],
                limit: LIMIT,
                ..RunFilter::default()
            };
            for run in self.runs.list(&filter).await?.0.iter().filter(|run| run.pr_head_dedup_key.is_some()) {
                match self.drop_if_old(&run.id).await {
                    Ok(was) => dropped += u64::from(was),
                    Err(error) => tracing::warn!(run = run.id, %error, "could not check a waiting request"),
                }
            }
        }
        Ok(dropped)
    }

    async fn drop_if_old(&self, run_id: &str) -> Result<bool> {
        let Some(run) = self.runs.get(run_id).await? else { return Ok(false) };
        let Some((repo, number, installation)) = run.state.get("trigger_payload").and_then(trigger_pull) else {
            return Ok(false);
        };
        let client = self.github.client_for(&installation, repo.as_str()).await?;
        Ok(self.drop_card(&client, &repo, number, run_id).await?.0)
    }
}

fn workflows(policy: &GitHubPolicy) -> Vec<&str> {
    let mut ids: Vec<&str> =
        policy.rules.iter().filter(|r| r.dedupe == Dedupe::PrHead).map(|r| r.workflow_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

#[cfg(test)]
#[path = "cards_tests.rs"]
mod tests;

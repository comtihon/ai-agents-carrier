//! What was used for a subject: a pull request, or else one run.
//!
//! Every attempt of a job and every call of the meta-agent has one entry,
//! under an id of its own. Entries hold totals and are replaced, never added
//! to, so an end that is told twice counts once. They outlive their runs:
//! the next run for the same pull request goes on counting.

use std::collections::BTreeSet;
use std::sync::Arc;

use carrier_agents::tokens::Tokens;
use carrier_core::live::LIVE_TOKEN_USAGE;
use carrier_core::model::{Document, Run};
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::outcome::JobOutcome;

/// Tokens of one attempt, or of the meta-agent for one decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenEntry {
    /// The attempt's job run, or a random id for a decision.
    #[serde(alias = "_id")]
    pub id: String,
    /// `owner/repo#number`, or a run id.
    pub subject: String,
    pub run_id: String,
    pub step_id: String,
    /// `None` = the meta-agent.
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub tokens: Tokens,
    /// False while the attempt works, and for good when its agent did not say
    /// what it used: `tokens` is then the least it used.
    #[serde(default)]
    pub reported: bool,
    /// Not used, but allowed by a person on top of the budget.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub granted: u64,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde asks for a reference
fn is_zero(number: &u64) -> bool {
    *number == 0
}

impl Document for TokenEntry {
    const COLLECTION: &'static str = "dynamic_token_usage";
    const KIND: &'static str = "token usage entry";

    fn id(&self) -> &str {
        &self.id
    }
}

/// Whom an entry is for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Account {
    pub subject: String,
    pub run_id: String,
    pub step_id: String,
}

impl Account {
    /// The pull request in the run's trigger, whichever workflow it started.
    pub(crate) fn of(run: &Run, step_id: &str) -> Self {
        let subject = run.state.get("trigger_payload").and_then(pull_request).unwrap_or_else(|| run.id.clone());
        Self { subject, run_id: run.id.clone(), step_id: step_id.to_owned() }
    }

    fn entry(&self, id: &str, job_id: Option<&str>, tokens: Tokens, reported: bool) -> TokenEntry {
        TokenEntry {
            id: id.to_owned(),
            subject: self.subject.clone(),
            run_id: self.run_id.clone(),
            step_id: self.step_id.clone(),
            job_id: job_id.map(str::to_owned),
            tokens,
            reported,
            granted: 0,
            updated_at: Utc::now(),
        }
    }
}

fn pull_request(trigger: &Value) -> Option<String> {
    let repo = trigger.get("repo")?.as_str().map(str::trim).filter(|repo| !repo.is_empty())?;
    let number = match trigger.get("pr_number")? {
        Value::String(number) => number.trim().parse::<u64>().ok()?,
        number => number.as_u64()?,
    };
    Some(format!("{repo}#{number}"))
}

/// Everything that was used for a subject.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Used {
    pub tokens: Tokens,
    /// What people allowed on top of the budget.
    pub granted: u64,
    /// Jobs whose agents did not say what they used, or not all of it.
    pub unknown_jobs: BTreeSet<String>,
}

impl Used {
    /// The fields of the step's result.
    pub fn fields(&self, budget: Option<u64>) -> Object {
        let budget = budget.map(|budget| budget.saturating_add(self.granted));
        let Tokens { input, cached_input, output } = self.tokens;
        let tokens =
            json!({ "input": input, "cached_input": cached_input, "output": output, "total": self.tokens.total() });
        Object::from_iter([
            ("tokens_used".to_owned(), tokens),
            ("token_budget".to_owned(), json!(budget)),
            ("usage_unknown_jobs".to_owned(), json!(self.unknown_jobs)),
        ])
    }
}

#[derive(Clone)]
pub(crate) struct Ledger {
    entries: Arc<dyn Repository<TokenEntry>>,
}

impl Ledger {
    pub fn new(entries: Arc<dyn Repository<TokenEntry>>) -> Self {
        Self { entries }
    }

    pub async fn used(&self, subject: &str) -> Result<Used> {
        let filter = Object::from_iter([("subject".to_owned(), subject.into())]);
        let mut used = Used::default();
        for entry in self.entries.find(filter).await? {
            used.tokens = used.tokens.plus(entry.tokens);
            used.granted = used.granted.saturating_add(entry.granted);
            used.unknown_jobs.extend(entry.job_id.filter(|_| !entry.reported));
        }
        Ok(used)
    }

    /// An agent gets to work. From now on the attempt counts as one with
    /// unknown usage, however it is cut off.
    pub async fn started(&self, account: &Account, attempt: &str, job_id: &str) -> Result<()> {
        match self.entries.insert(&account.entry(attempt, Some(job_id), Tokens::default(), false)).await {
            // Taken up again.
            Err(Error::Conflict(_)) => Ok(()),
            inserted => inserted,
        }
    }

    pub async fn working(&self, account: &Account, attempt: &str, job_id: &str, so_far: Tokens) -> Result<()> {
        self.entries.put(&account.entry(attempt, Some(job_id), so_far, false)).await
    }

    /// `state`: of the attempt's job run.
    pub async fn ended(
        &self,
        account: &Account,
        attempt: &str,
        job_id: &str,
        outcome: &JobOutcome,
        state: &Object,
    ) -> Result<()> {
        let (tokens, reported) = of_attempt(job_id, outcome, state);
        self.entries.put(&account.entry(attempt, Some(job_id), tokens, reported)).await
    }

    /// A person allowed `tokens` more. Counted once for each `decision`.
    pub async fn granted(&self, account: &Account, decision: &str, tokens: u64) -> Result<()> {
        let mut entry = account.entry(&format!("granted-{}-{decision}", account.run_id), None, Tokens::default(), true);
        entry.granted = tokens;
        self.entries.put(&entry).await
    }

    pub async fn decided(&self, account: &Account, tokens: Tokens) -> Result<()> {
        if tokens.total() == 0 {
            return Ok(());
        }
        self.entries.put(&account.entry(&uuid::Uuid::new_v4().to_string(), None, tokens, true)).await
    }
}

/// What the working agent said it used so far.
pub(crate) fn live(job_id: &str, state: &Object) -> Option<Tokens> {
    Tokens::read(state.get(&format!("{LIVE_TOKEN_USAGE}{job_id}"))?)
}

/// What an attempt used, and whether that is all of it.
fn of_attempt(job_id: &str, outcome: &JobOutcome, state: &Object) -> (Tokens, bool) {
    let field = |key: String| outcome.output.as_ref().and_then(|output| output.get(&key));
    let own = [format!("_agent_token_usage_{job_id}"), format!("_meta_token_usage_{job_id}")];
    let own = Tokens::sum(own.into_iter().filter_map(field));
    // Both are totals of the attempt. Not every end has an output, and a
    // process that took over may have seen the last turns only.
    let own = own.into_iter().chain(live(job_id, state)).max_by_key(Tokens::total);
    let shown = state.get(&format!("{LIVE_TOKEN_USAGE}{job_id}"));
    let incomplete = shown.is_some_and(|shown| shown.get("incomplete") == Some(&Value::Bool(true)));
    let judged = field("_judge_token_usage".into()).and_then(Tokens::read).unwrap_or_default();
    (own.unwrap_or_default().plus(judged), own.is_some() && !incomplete)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subject_is_the_pull_request_or_the_run() {
        let subject = |trigger: Value| {
            let mut run = Run::new("r1", "w", "");
            run.state.insert("trigger_payload".into(), trigger);
            Account::of(&run, "s").subject
        };
        assert_eq!(subject(json!({"repo": "o/r", "pr_number": 7})), "o/r#7");
        assert_eq!(subject(json!({"repo": "o/r", "pr_number": "7"})), "o/r#7");
        for other in [json!(null), json!({"repo": "o/r", "pr_number": null}), json!({"repo": "", "pr_number": 7})] {
            assert_eq!(subject(other), "r1");
        }
    }

    #[test]
    fn an_attempt_without_a_report_is_not_free() {
        let state = |live: Value| Object::from_iter([("_live_token_usage_a".to_owned(), live)]);
        let output = json!({
            "_agent_token_usage_a": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12},
            "_judge_token_usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
        });
        let done = JobOutcome::finished(output.as_object().unwrap().clone());
        let of = |outcome: &JobOutcome, state: &Object| {
            let (tokens, reported) = of_attempt("a", outcome, state);
            (tokens.total(), reported)
        };
        assert_eq!(of(&done, &Object::new()), (14, true));
        assert_eq!(of(&done, &state(json!({"total_tokens": 20}))), (22, true));
        let failed = JobOutcome::failed("x");
        assert_eq!(of(&failed, &state(json!({"total_tokens": 20}))), (20, true));
        assert_eq!(of(&failed, &state(json!({"total_tokens": 20, "incomplete": true}))), (20, false));
        assert_eq!(of(&failed, &Object::new()), (0, false));
    }
}

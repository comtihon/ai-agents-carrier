//! Everything a dynamic step knows about its run: `Run::dynamic[step id]`.
//!
//! The serde form is the wire and database format, read by carrier-bridge and
//! written by other carrier versions. The record only grows: removed jobs and
//! superseded attempts stay, with their reasons.

mod decision;
mod job;

use std::collections::BTreeMap;

use carrier_agents::tokens::Tokens;
use carrier_core::ports::Usage;
use carrier_core::Value;
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

pub use decision::{Decision, DecisionKind, Situation, SituationKind};
pub use job::{AttemptReason, AttemptStatus, CreatedBy, Job, JobAttempt, JobNote, JobStatus};

use crate::text::clip;

const MAX_EVENTS: usize = 500;

fn moments<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, DateTime<Utc>>, D::Error> {
    let texts = BTreeMap::<String, String>::deserialize(d)?;
    let read = |(key, text): (String, String)| read_moment(&text).map(|at| (key, at));
    texts.into_iter().map(read).collect::<Result<_, _>>().map_err(serde::de::Error::custom)
}

fn read_moment(text: &str) -> chrono::ParseResult<DateTime<Utc>> {
    let zoned = DateTime::parse_from_rfc3339(text).map(|at| at.with_timezone(&Utc));
    zoned.or_else(|_| text.parse::<NaiveDateTime>().map(|at| at.and_utc()))
}

fn keep_last<T>(items: &mut Vec<T>, max: usize) {
    items.drain(..items.len().saturating_sub(max));
}

/// A line of the step's history, for people.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DagEvent {
    #[serde(default = "Utc::now")]
    pub ts: DateTime<Utc>,
    pub kind: String,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DynamicStatus {
    #[default]
    Planning,
    Running,
    WaitingApproval,
    Completed,
    Failed,
    /// Over, successfully as far as carrier can tell, but a person must act.
    NeedsHuman,
}

impl DynamicStatus {
    pub fn name(self) -> &'static str {
        match self {
            Self::Planning => "planning",
            Self::Running => "running",
            Self::WaitingApproval => "waiting_approval",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::NeedsHuman => "needs_human",
        }
    }

    pub fn is_over(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::NeedsHuman)
    }
}

/// A validator's `fail`, not sent back yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rejection {
    pub validator: String,
    pub attempt: u32,
    pub feedback: String,
    /// The jobs it wants to redo their part.
    pub handback: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DynamicRecord {
    pub step_id: String,
    pub status: DynamicStatus,
    pub jobs: Vec<Job>,
    /// Which agent took each place of the pool that asks for a role.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub cast: BTreeMap<String, String>,
    pub decisions: Vec<Decision>,
    pub events: Vec<DagEvent>,
    /// Not decided yet.
    pub situations: Vec<Situation>,
    pub replans: u32,
    pub rearrangements: u32,
    /// The meta-agent declared the work done.
    pub finished: bool,
    pub summary: Option<String>,
    pub error: Option<String>,
    /// Tokens of the meta-agent.
    pub usage: BTreeMap<String, u64>,
    /// Quota keys (`agent:…`, `runner:…`, `pool:…`) out of quota, until when.
    #[serde(deserialize_with = "moments")]
    pub limited: BTreeMap<String, DateTime<Utc>>,
    /// Job → how often validators sent it back.
    pub review_rounds: BTreeMap<String, u32>,
    pub needs_human: bool,
    pub needs_human_question: Option<String>,
    /// `{do_first, solution, then}`, as an agent proposed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_human_solution: Option<Value>,
    /// Execution job → the commit it last pushed.
    pub job_head_sha: BTreeMap<String, String>,
    /// Validators that turned the work down while others still look at it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rejections: Vec<Rejection>,
    /// Validator → the commit it last turned down.
    pub validator_last_sha: BTreeMap<String, String>,
    /// Why no change of the jobs can solve the problem.
    pub blocked_by_repository: Option<String>,
    /// Edits in files the jobs may not push, for somebody else to decide about.
    pub proposed_change: Option<Value>,
    /// The step ended because of `limits.token_budget`.
    pub budget_exceeded: bool,
    /// Decisions in a row the meta-agent gave no usable answer for.
    pub meta_failures: u32,
    /// It is not asked again before.
    #[serde(deserialize_with = "job::moment")]
    pub meta_retry_at: Option<DateTime<Utc>>,
    // Of older records.
    pub delegations: u32,
    pub expanded: bool,
}

impl DynamicRecord {
    pub fn new(step_id: &str) -> Self {
        Self { step_id: step_id.to_owned(), ..Self::default() }
    }

    pub fn job(&self, id: &str) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }

    pub(crate) fn job_mut(&mut self, id: &str) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.spec.id == id)
    }

    pub fn active_jobs(&self) -> impl Iterator<Item = &Job> {
        self.jobs.iter().filter(|j| j.active())
    }

    pub fn running(&self) -> impl Iterator<Item = &Job> {
        self.jobs.iter().filter(|j| j.status == JobStatus::Running)
    }

    /// Decisions that wait for a person.
    pub fn open_decisions(&self) -> impl Iterator<Item = &Decision> {
        self.decisions.iter().filter(|d| !d.resolved)
    }

    pub(crate) fn log(&mut self, kind: impl Into<String>, job_id: Option<&str>, detail: &str) {
        let detail = clip(detail, 2000).to_owned();
        self.events.push(DagEvent { ts: Utc::now(), kind: kind.into(), job_id: job_id.map(str::to_owned), detail });
        keep_last(&mut self.events, MAX_EVENTS);
    }

    /// Whether the meta-agent is given time before it is asked again.
    pub(crate) fn meta_rests(&self, now: DateTime<Utc>) -> bool {
        self.meta_retry_at.is_some_and(|at| at > now)
    }

    pub(crate) fn meta_answered(&mut self) {
        (self.meta_failures, self.meta_retry_at) = (0, None);
    }

    pub(crate) fn spend(&mut self, usage: &Usage) {
        let tokens = Tokens::of_call(usage);
        let tokens = [
            ("input_tokens", tokens.input - tokens.cached_input),
            ("cache_read_tokens", tokens.cached_input),
            ("output_tokens", tokens.output),
            ("total_tokens", tokens.total()),
        ];
        for (kind, tokens) in tokens.into_iter().filter(|(_, tokens)| *tokens > 0) {
            *self.usage.entry(kind.to_owned()).or_default() += tokens;
        }
    }
}

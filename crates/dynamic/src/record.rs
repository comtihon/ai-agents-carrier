//! Everything a dynamic step knows about its run: `Run::dynamic[step id]`.
//!
//! The serde form is the wire and database format, read by carrier-bridge and
//! written by other carrier versions. The record only grows: removed jobs and
//! superseded attempts stay, with their reasons.

use std::collections::BTreeMap;

use carrier_core::ports::Usage;
use carrier_core::{Object, Value};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

use crate::config::JobSpec;
use crate::text::clip;

const MAX_EVENTS: usize = 500;
const MAX_NOTES: usize = 50;

/// A time that may lack its zone, which then is UTC.
fn moment<'de, D: Deserializer<'de>>(d: D) -> Result<Option<DateTime<Utc>>, D::Error> {
    Option::<String>::deserialize(d)?.map(|text| read_moment(&text).map_err(serde::de::Error::custom)).transpose()
}

fn moments<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, DateTime<Utc>>, D::Error> {
    let texts = BTreeMap::<String, String>::deserialize(d)?;
    let read = |(key, text): (String, String)| read_moment(&text).map(|at| (key, at));
    texts.into_iter().map(read).collect::<Result<_, _>>().map_err(serde::de::Error::custom)
}

fn read_moment(text: &str) -> chrono::ParseResult<DateTime<Utc>> {
    let zoned = DateTime::parse_from_rfc3339(text).map(|at| at.with_timezone(&Utc));
    zoned.or_else(|_| text.parse::<NaiveDateTime>().map(|at| at.and_utc()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Pending,
    Running,
    Finished,
    Failed,
    /// Stopped until the meta-agent or a person decides about it.
    Waiting,
    Skipped,
    Cancelled,
    /// Taken out of the plan.
    Removed,
}

impl JobStatus {
    pub fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Waiting => "waiting",
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
            Self::Removed => "removed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    Running,
    Finished,
    Failed,
    Cancelled,
    /// The agent stopped to ask.
    NeedsInput,
}

/// Why an attempt was started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptReason {
    #[default]
    Initial,
    Retry,
    /// The job was sent back to work.
    Rewind,
    UpstreamChanged,
    /// Its question was answered.
    Answer,
    /// It was told something it did not take while it ran.
    Message,
    /// Only as a pending reason: it waits for its runtime's quota.
    UsageLimit,
    /// The quota is back.
    Resume,
    /// The previous attempt was cut off, or started over on request.
    Restart,
    /// Written by an older version.
    #[serde(other)]
    Unknown,
}

impl AttemptReason {
    pub fn name(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Retry => "retry",
            Self::Rewind => "rewind",
            Self::UpstreamChanged => "upstream_changed",
            Self::Answer => "answer",
            Self::Message => "message",
            Self::UsageLimit => "usage_limit",
            Self::Resume => "resume",
            Self::Restart => "restart",
            Self::Unknown => "unknown",
        }
    }
}

/// One try of a job, which is a run of its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobAttempt {
    pub n: u32,
    /// The job run. Known before the run is created, so that starting it twice
    /// is noticed.
    #[serde(default)]
    pub child_run_id: Option<String>,
    pub status: AttemptStatus,
    #[serde(default = "Utc::now")]
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub reason: AttemptReason,
    #[serde(default)]
    pub feedback: Option<String>,
    #[serde(default)]
    pub output: Option<Object>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    /// The usage limit it stopped on; such an attempt uses up no retry.
    #[serde(default)]
    pub usage_limit: Option<Value>,
    #[serde(default)]
    pub needs_human: bool,
}

/// Something a job must know. Notes add up, so a job sent back twice sees both
/// reasons.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobNote {
    #[serde(default = "Utc::now")]
    pub ts: DateTime<Utc>,
    /// `validator:<job>`, `handoff:<job>`, `meta`, `human` or `system`.
    pub source: String,
    pub text: String,
    /// Attempts the job had by then: the next one is the first to see it.
    #[serde(default)]
    pub after_attempt: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreatedBy {
    #[default]
    Meta,
    /// The step's own `plan`.
    Author,
    /// A person who edited a proposed plan.
    Human,
    Dispatcher,
    Planner,
    Delegation,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    #[serde(flatten)]
    pub spec: JobSpec,
    pub status: JobStatus,
    #[serde(default)]
    pub attempts: Vec<JobAttempt>,
    #[serde(default)]
    pub notes: Vec<JobNote>,
    /// Why the next attempt runs; `None` = it is the first.
    #[serde(default)]
    pub pending_reason: Option<AttemptReason>,
    #[serde(default)]
    pub pending_answers: Option<Object>,
    /// Out of quota: the next attempt does not start earlier.
    #[serde(default, deserialize_with = "moment")]
    pub resume_at: Option<DateTime<Utc>>,
    /// Since when it waits for quota, until an attempt gets past the limit.
    #[serde(default, deserialize_with = "moment")]
    pub limit_since: Option<DateTime<Utc>>,
    /// Waits in a row whose end the runtime did not tell.
    #[serde(default)]
    pub limit_waits: u32,
    #[serde(default)]
    pub created_by: CreatedBy,
    // Of older records; clients still read them.
    #[serde(default)]
    pub delegated_by: Option<String>,
    #[serde(default)]
    pub awaiting: Vec<String>,
    #[serde(default)]
    pub pending_feedback: Option<String>,
}

impl std::ops::Deref for Job {
    type Target = JobSpec;
    fn deref(&self) -> &JobSpec {
        &self.spec
    }
}

impl Job {
    pub fn new(spec: JobSpec, created_by: CreatedBy) -> Self {
        Self {
            spec,
            status: JobStatus::Pending,
            attempts: Vec::new(),
            notes: Vec::new(),
            pending_reason: None,
            pending_answers: None,
            resume_at: None,
            limit_since: None,
            limit_waits: 0,
            created_by,
            delegated_by: None,
            awaiting: Vec::new(),
            pending_feedback: None,
        }
    }

    pub fn last(&self) -> Option<&JobAttempt> {
        self.attempts.last()
    }

    pub fn attempt(&self, n: u32) -> Option<&JobAttempt> {
        self.attempts.iter().find(|a| a.n == n)
    }

    pub(crate) fn attempt_mut(&mut self, n: u32) -> Option<&mut JobAttempt> {
        self.attempts.iter_mut().find(|a| a.n == n)
    }

    /// What the last successful attempt returned.
    pub fn output(&self) -> Option<&Object> {
        let finished = self.attempts.iter().rev().filter(|a| a.status == AttemptStatus::Finished);
        finished.filter_map(|a| a.output.as_ref()).next()
    }

    /// Still part of the plan.
    pub fn active(&self) -> bool {
        !matches!(self.status, JobStatus::Removed | JobStatus::Cancelled)
    }

    pub(crate) fn is_waiting_for_quota(&self) -> bool {
        self.status == JobStatus::Pending && self.pending_reason == Some(AttemptReason::UsageLimit)
    }

    pub(crate) fn note(&mut self, source: impl Into<String>, text: &str) {
        self.notes.push(JobNote {
            ts: Utc::now(),
            source: source.into(),
            text: clip(text, 4000).to_owned(),
            after_attempt: self.attempts.len(),
        });
        keep_last(&mut self.notes, MAX_NOTES);
    }
}

fn keep_last<T>(items: &mut Vec<T>, max: usize) {
    items.drain(..items.len().saturating_sub(max));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SituationKind {
    /// A new request.
    Start,
    /// Nothing runs or can run.
    PhaseDone,
    /// Of older records: validators are handled by rules now.
    ChangeRequest,
    /// An attempt ended with questions.
    Question,
    /// A working agent asks and waits.
    LiveQuestion,
    NeedsHelp,
    /// A job failed for good.
    Failure,
    Rejected,
    HumanAnswer,
}

impl SituationKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::PhaseDone => "phase_done",
            Self::ChangeRequest => "change_request",
            Self::Question => "question",
            Self::LiveQuestion => "live_question",
            Self::NeedsHelp => "needs_help",
            Self::Failure => "failure",
            Self::Rejected => "rejected",
            Self::HumanAnswer => "human_answer",
        }
    }

    /// Asks for the next phase of the work.
    pub(crate) fn is_phase(self) -> bool {
        matches!(self, Self::Start | Self::PhaseDone)
    }

    /// Its job stands still until it is decided about.
    pub(crate) fn blocks(self) -> bool {
        matches!(self, Self::Question | Self::LiveQuestion | Self::NeedsHelp | Self::Failure)
    }
}

/// Something the meta-agent has to decide about.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Situation {
    pub kind: SituationKind,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub attempt: Option<u32>,
    #[serde(default)]
    pub detail: Object,
    #[serde(default = "Utc::now")]
    pub ts: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    /// The jobs of a phase.
    Plan,
    /// A change of the plan in reaction to an event.
    Rearrange,
    /// Only tells agents something.
    Answer,
    /// The meta-agent asks a person.
    Question,
    /// A budget is used up.
    Escalation,
    // Of older records.
    Handback,
    Delegate,
}

impl DecisionKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Rearrange => "rearrange",
            Self::Answer => "answer",
            Self::Question => "question",
            Self::Escalation => "escalation",
            Self::Handback => "handback",
            Self::Delegate => "delegate",
        }
    }
}

/// A decision, applied (`resolved`) or waiting for a person.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub id: String,
    pub kind: DecisionKind,
    pub summary: String,
    /// `{summary, actions, situations}`; of a question `{question, job_id}`.
    #[serde(default)]
    pub payload: Object,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub resolved: bool,
    #[serde(default)]
    pub approved: Option<bool>,
    #[serde(default)]
    pub reason: Option<String>,
}

impl Decision {
    pub(crate) fn new(kind: DecisionKind, summary: &str, payload: Object) -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        Self {
            id: clip(&id, 10).to_owned(),
            kind,
            summary: clip(summary, 2000).to_owned(),
            payload,
            created_at: Utc::now(),
            resolved: false,
            approved: None,
            reason: None,
        }
    }

    pub(crate) fn resolve(&mut self, approved: bool, reason: Option<String>) {
        (self.resolved, self.approved, self.reason) = (true, Some(approved), reason);
    }

    pub(crate) fn job_id(&self) -> Option<&str> {
        self.payload.get("job_id").and_then(Value::as_str)
    }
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

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DynamicRecord {
    pub step_id: String,
    pub status: DynamicStatus,
    pub jobs: Vec<Job>,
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
    /// Execution job → the commit it last pushed.
    pub job_head_sha: BTreeMap<String, String>,
    /// Validator → the commit it last turned down.
    pub validator_last_sha: BTreeMap<String, String>,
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

    pub(crate) fn spend(&mut self, usage: &Usage) {
        let total = usage.input_tokens + usage.output_tokens;
        let tokens =
            [("input_tokens", usage.input_tokens), ("output_tokens", usage.output_tokens), ("total_tokens", total)];
        for (kind, tokens) in tokens.into_iter().filter(|(_, tokens)| *tokens > 0) {
            *self.usage.entry(kind.to_owned()).or_default() += tokens;
        }
    }
}

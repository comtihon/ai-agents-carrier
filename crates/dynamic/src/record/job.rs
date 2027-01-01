//! The jobs of a plan and their attempts.

use carrier_core::{Object, Value};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

use super::{keep_last, read_moment};
use crate::config::{JobCategory, JobSpec};
use crate::outcome::{last_words, verdict_of, Verdict};
use crate::text::clip;

const MAX_NOTES: usize = 50;

/// A time that may lack its zone, which then is UTC.
pub(super) fn moment<'de, D: Deserializer<'de>>(d: D) -> Result<Option<DateTime<Utc>>, D::Error> {
    Option::<String>::deserialize(d)?.map(|text| read_moment(&text).map_err(serde::de::Error::custom)).transpose()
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

    /// What the last attempt that said anything said, successful or not.
    pub(crate) fn last_words(&self) -> Option<String> {
        self.attempts.iter().rev().find_map(|attempt| attempt.output.as_ref().and_then(last_words))
    }

    /// What the last successful attempt returned. A validator that turned the
    /// work down did its job, also when its attempt failed because it asked for
    /// a person.
    pub fn output(&self) -> Option<&Object> {
        let turned_down = |a: &JobAttempt| {
            self.category == JobCategory::Validation
                && a.status == AttemptStatus::Failed
                && verdict_of(a.output.as_ref()) == Verdict::Fail
        };
        let counts = |a: &&JobAttempt| a.status == AttemptStatus::Finished || turned_down(a);
        self.attempts.iter().rev().filter(counts).filter_map(|a| a.output.as_ref()).next()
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

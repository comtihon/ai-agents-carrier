//! What the meta-agent has to decide about, and what was decided.

use carrier_core::{Object, Value};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::text::clip;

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
    /// The agents cannot go on without a person, with `ask_when_stuck`.
    Stuck,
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
            Self::Stuck => "stuck",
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

    /// Asks for more tokens than `limits.token_budget`: how many.
    pub(crate) fn tokens_wanted(&self) -> Option<u64> {
        self.payload.get("tokens").and_then(Value::as_u64)
    }

    pub(crate) fn job_id(&self) -> Option<&str> {
        self.payload.get("job_id").and_then(Value::as_str)
    }
}

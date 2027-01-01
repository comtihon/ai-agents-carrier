//! What a step waits for, and what continues it.
//!
//! A step suspends with [`Waiting::suspend`] and reads the answer with
//! [`Resume::of`] when it runs again. The run service maps the kind to a run
//! status; nothing else needs to know which step type is waiting.
//!
//! A step that nobody will continue, because it polls (CI checks, a busy lock,
//! a free slot), does not suspend: it returns
//! [`NodeOutcome::Again`] and runs again after that time with its scratch. The
//! run and the step stay `running`, the visit is not counted again, and the
//! `when` guard is not evaluated again. [`crate::step::is_replay`] holds then:
//! effects of the earlier executions exist.

use carrier_graph::{Interrupt, NodeContext, NodeError, NodeOutcome};
use serde::{Deserialize, Serialize};

use crate::model::{RunPause, RunStatus, StepStatus};
use crate::{json, Error, Object, Result, Value};

/// Interrupt kinds as stored in checkpoints.
pub mod kind {
    /// A person approves or rejects.
    pub const APPROVAL: &str = "approval";
    /// A person answers questions.
    pub const ASK_CONTEXT: &str = "ask_context";
    /// A detached agent reports its output.
    pub const AGENT: &str = "agent";
    /// The runtime has quota again.
    pub const QUOTA: &str = "quota";
}

/// Why a step is suspended. The payload clients see as `interrupt_payload` is
/// [`Waiting::payload`]; carrier-bridge picks its panel by the `type` in it.
#[derive(Debug, Clone, PartialEq)]
pub enum Waiting {
    Approval {
        /// Shown as is: rendered `interrupt_payload`, a `datasource_approval`
        /// or a `dynamic_approval`.
        payload: Object,
        /// A rejection is an instruction to this step (re-plan), so the run
        /// that goes on to its end is `completed`, not `rejected`.
        rejection_continues: bool,
    },
    Questions(Vec<String>),
    Agent {
        agent_url: String,
    },
    Quota(RunPause),
}

/// Storage form of [`Waiting::Approval`].
#[derive(Serialize, Deserialize)]
struct ApprovalPayload {
    payload: Object,
    #[serde(default)]
    rejection_continues: bool,
}

impl Waiting {
    pub fn approval(payload: Object) -> Self {
        Self::Approval { payload, rejection_continues: false }
    }

    pub fn into_interrupt(self) -> Interrupt {
        match self {
            Self::Approval { payload, rejection_continues } => Interrupt::new(
                kind::APPROVAL,
                json!({ "payload": payload, "rejection_continues": rejection_continues }),
            ),
            Self::Questions(questions) => Interrupt::new(kind::ASK_CONTEXT, json!({ "questions": questions })),
            Self::Agent { agent_url } => Interrupt::new(kind::AGENT, json!({ "agent_url": agent_url })),
            Self::Quota(pause) => Interrupt::new(kind::QUOTA, json!(pause)),
        }
    }

    pub fn from_interrupt(interrupt: &Interrupt) -> Result<Self> {
        let payload = &interrupt.payload;
        let broken = |e: serde_json::Error| Error::Internal(format!("interrupt '{}': {e}", interrupt.kind));
        match interrupt.kind.as_str() {
            kind::APPROVAL => {
                let stored = ApprovalPayload::deserialize(payload).map_err(broken)?;
                Ok(Self::Approval { payload: stored.payload, rejection_continues: stored.rejection_continues })
            }
            kind::ASK_CONTEXT => Vec::<String>::deserialize(&payload["questions"]).map(Self::Questions).map_err(broken),
            kind::AGENT => {
                String::deserialize(&payload["agent_url"]).map(|agent_url| Self::Agent { agent_url }).map_err(broken)
            }
            kind::QUOTA => RunPause::deserialize(payload).map(Self::Quota).map_err(broken),
            other => Err(Error::Internal(format!("unknown interrupt kind '{other}'"))),
        }
    }

    /// Suspend the step, storing nothing.
    pub fn suspend(self) -> NodeOutcome {
        NodeOutcome::suspend(self.into_interrupt())
    }

    /// Suspend and merge `update` into the state; `scratch` comes back in
    /// [`NodeContext::scratch`].
    pub fn suspend_with(self, update: Object, scratch: Option<Value>) -> NodeOutcome {
        NodeOutcome::Suspend { interrupt: self.into_interrupt(), update, scratch }
    }

    /// `interrupt_payload` of the run response.
    pub fn payload(&self) -> Value {
        match self {
            Self::Approval { payload, .. } => Value::Object(payload.clone()),
            Self::Questions(questions) => json!({ "type": "ask_context", "questions": questions }),
            Self::Agent { agent_url } => json!({ "type": "waiting_agent", "agent_url": agent_url }),
            Self::Quota(pause) => json!(pause),
        }
    }

    pub fn run_status(&self) -> RunStatus {
        match self {
            Self::Approval { .. } | Self::Questions(_) => RunStatus::WaitingApproval,
            Self::Agent { .. } => RunStatus::WaitingAgent,
            Self::Quota(_) => RunStatus::WaitingQuota,
        }
    }

    pub fn step_status(&self) -> StepStatus {
        match self {
            Self::Approval { .. } => StepStatus::WaitingApproval,
            Self::Questions(_) => StepStatus::WaitingClarification,
            Self::Agent { .. } => StepStatus::Running,
            Self::Quota(_) => StepStatus::WaitingQuota,
        }
    }

    /// Whether only somebody carrier knows may approve it.
    pub fn needs_login(&self) -> bool {
        matches!(self, Self::Approval { payload, .. } if payload.get(LOGIN_REQUIRED) == Some(&true.into()))
    }

    /// Whether `resume` approves what takes a person carrier knows, without one.
    pub fn lacks_login(&self, resume: &Resume) -> bool {
        let approves = matches!(resume, Resume::Decision(decision) if decision.approved && !decision.verified);
        approves && self.needs_login()
    }

    /// Whether `resume` answers what this step waits for.
    pub fn accepts(&self, resume: &Resume) -> bool {
        matches!(
            (self, resume),
            (Self::Approval { .. }, Resume::Decision(_))
                | (Self::Questions(_), Resume::Answers { .. })
                | (Self::Agent { .. }, Resume::AgentOutput { .. } | Resume::AgentFailed { .. })
                | (Self::Quota(_), Resume::QuotaAvailable)
        )
    }
}

/// Key of an approval's payload: `true` = only a [`Decision::verified`] one
/// approves it. Anybody who may decide can still reject.
pub const LOGIN_REQUIRED: &str = "login_required";

/// State key with every decision of the run, in order. A step writes only the
/// entries it adds; they are appended.
pub const APPROVAL_HISTORY: &str = "approval_history";

/// A person's verdict on an approval.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Decision {
    pub approved: bool,
    pub reason: Option<String>,
    /// State keys the approver changed; a dynamic step also takes structured values.
    pub corrections: Object,
    pub approver_name: Option<String>,
    pub approver_id: Option<String>,
    /// `ui`, `slack`, `mcp`, ...
    pub approver_source: Option<String>,
    /// RFC 3339.
    pub decided_at: Option<String>,
    /// Carrier knows in whose name it was decided: the REST API got a login
    /// token of theirs, or Slack signed the click of somebody with the email
    /// of a user. Never true for a link that anybody may open, nor for a tool
    /// call (management MCP, chat), which is how agents act on carrier.
    ///
    /// This is no proof that a person clicked. Carrier does not issue login
    /// tokens and is not told which client of the identity provider is the
    /// UI, so an agent that got hold of a person's token passes for them on
    /// the REST API.
    pub verified: bool,
    /// The request they were shown. An answer to another one than the run
    /// waits for now is refused; not stored.
    #[serde(skip)]
    pub request: Option<String>,
}

/// The value a suspended step is continued with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Resume {
    Decision(Decision),
    /// Answers by question index: `{"0": "yes"}`.
    Answers {
        answers: Object,
    },
    AgentOutput {
        output: Object,
    },
    /// The agent gave up. The compiler's step wrapper fails the step with this;
    /// a node never sees it.
    AgentFailed {
        error: String,
    },
    QuotaAvailable,
}

impl Resume {
    pub fn into_value(self) -> Value {
        json!(self)
    }

    /// The value the current step was resumed with; `None` on a first start.
    pub fn of(ctx: &NodeContext) -> Result<Option<Self>, NodeError> {
        let Some(value) = &ctx.resume else { return Ok(None) };
        Self::deserialize(value)
            .map(Some)
            .map_err(|e| NodeError::Fatal(format!("step '{}' was resumed with an unreadable value: {e}", ctx.node)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupts_round_trip_and_show_what_clients_expect() {
        let approval = Waiting::Approval {
            payload: Object::from_iter([("plan".to_owned(), json!("ship it"))]),
            rejection_continues: true,
        };
        let questions = Waiting::Questions(vec!["Which repo?".into()]);
        let agent = Waiting::Agent { agent_url: "http://pod:8000".into() };
        let cases = [
            (approval, json!({"plan": "ship it"}), RunStatus::WaitingApproval),
            (questions, json!({"type": "ask_context", "questions": ["Which repo?"]}), RunStatus::WaitingApproval),
            (agent, json!({"type": "waiting_agent", "agent_url": "http://pod:8000"}), RunStatus::WaitingAgent),
        ];
        for (waiting, payload, status) in cases {
            assert_eq!(waiting.payload(), payload);
            assert_eq!(waiting.run_status(), status);
            assert_eq!(Waiting::from_interrupt(&waiting.clone().into_interrupt()), Ok(waiting));
        }
    }

    #[test]
    fn resume_values_have_a_stable_stored_form() {
        let decision = Resume::Decision(Decision { approved: true, ..Decision::default() }).into_value();
        assert_eq!(decision["type"], "decision");
        assert_eq!(decision["approved"], true);
        assert_eq!(Resume::QuotaAvailable.into_value(), json!({"type": "quota_available"}));
    }
}

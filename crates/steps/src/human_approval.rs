use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::interrupt::{Decision, Resume, Waiting, APPROVAL_HISTORY, LOGIN_REQUIRED};
use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::{ChatAddon, Notifier, Suspension, NOT_SENT};
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_net::mask::masker;
use serde::{Deserialize, Serialize};

use crate::notify::{NotifySpec, SuspensionNotifier};
use crate::outcome::{Outcome, Output};
use crate::{fields, template};

/// `human_approval`: suspends the run until a person approves or rejects.
pub struct HumanApproval {
    notifier: Arc<SuspensionNotifier>,
}

impl HumanApproval {
    pub fn new(notifier: Arc<SuspensionNotifier>) -> Self {
        Self { notifier }
    }
}

#[derive(Deserialize)]
struct Config {
    /// What the approver sees.
    #[serde(default, deserialize_with = "fields::object")]
    interrupt_payload: Object,
    #[serde(default)]
    notify: Option<NotifySpec>,
    /// Post it with buttons in the approvals channel, without a message of
    /// one's own in `notify`.
    #[serde(default, flatten)]
    chat: ChatAddon,
    /// Only somebody carrier knows approves it; an open link does not.
    #[serde(default)]
    login_required: bool,
    /// What exactly is approved, such as a digest: goes into the history, so
    /// that a later step can tell what the approval is worth.
    #[serde(default)]
    about: Option<String>,
    /// State key for `{approved, about, reason}`, for the agents that go on.
    #[serde(default)]
    answer_key: Option<String>,
}

#[async_trait]
impl StepType for HumanApproval {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "human_approval", label: "Human Approval", integration: None, trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits { multi_route: true, uncounted: true, ..Traits::default() }
    }

    fn implicit_reads(&self, _: &Step, _: &WorkflowDefinition) -> Option<Vec<String>> {
        Some(vec!["plan".into()])
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let mut config: Config = step.parse()?;
        if let Some(notify) = &config.notify {
            notify.validate().map_err(|e| Error::Invalid(format!("step '{}': {e}", step.id)))?;
        }
        if config.interrupt_payload.is_empty() {
            config.interrupt_payload.insert("plan".into(), "{plan}".into());
        }
        let output = Output::or(step, "approved".into());
        Ok(Arc::new(HumanApprovalNode { output, config, notifier: Arc::clone(&self.notifier) }))
    }
}

/// What the step remembers of its request.
#[derive(Default, Serialize, Deserialize)]
struct Asked {
    /// `about` as it was when the person was asked: they decide on that,
    /// whatever became of the state since.
    about: Option<String>,
}

struct HumanApprovalNode {
    output: Output,
    config: Config,
    notifier: Arc<SuspensionNotifier>,
}

#[async_trait]
impl Node for HumanApprovalNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        match Resume::of(&ctx)? {
            None => Ok(self.ask(&ctx).await),
            Some(Resume::Decision(decision)) => {
                let asked = ctx.scratch.and_then(|asked| serde_json::from_value(asked).ok()).unwrap_or_default();
                Ok(NodeOutcome::Done(self.record(decision, asked)))
            }
            Some(_) => Err(NodeError::Fatal(format!("step '{}' waits for a decision, not for this answer", ctx.node))),
        }
    }
}

impl HumanApprovalNode {
    async fn ask(&self, ctx: &NodeContext) -> NodeOutcome {
        let payload = self.config.interrupt_payload.iter().map(|(name, value)| {
            let value = match value {
                Value::String(text) => Value::String(template::text(text, &ctx.state)),
                other => other.clone(),
            };
            (name.clone(), value)
        });
        // As it is stored: people see it in the chat, too, and an answer names
        // the request by what it shows.
        let mut payload = match masker().mask_known(Value::Object(payload.collect())) {
            Value::Object(payload) => payload,
            _ => Object::new(),
        };
        if self.config.login_required {
            payload.insert(LOGIN_REQUIRED.into(), true.into());
        }
        let mut update = Object::new();
        if let Some(spec) = &self.config.notify {
            let at = Suspension::of(ctx);
            update = self.notifier.approval(at, spec).await;
        }
        let mut told = self.notifier.decisions(Suspension::of(ctx), &self.config.chat, &payload).await;
        if let Some(problem) = told.shift_remove(NOT_SENT) {
            payload.insert(NOT_SENT.into(), problem);
        }
        update.extend(told);
        // A route or template that reads the key while the run waits again
        // must not see the previous round's approval.
        if ctx.state.get(&self.output.key).is_some_and(carrier_expr::truthy) {
            update.insert(self.output.key.clone(), false.into());
        }
        let about =
            self.config.about.as_ref().map(|about| masker().mask_known(template::text(about, &ctx.state).into()));
        let asked = Asked { about: about.as_ref().and_then(Value::as_str).map(str::to_owned) };
        Waiting::approval(payload).suspend_with(update, Some(json!(asked)))
    }

    fn record(&self, decision: Decision, Asked { about }: Asked) -> Object {
        let mut corrections = decision.corrections;
        // Nobody edits what was decided before.
        corrections.shift_remove(APPROVAL_HISTORY);
        // The fields of such a request describe it and are no state.
        if self.config.interrupt_payload.get("type").is_some_and(|kind| kind == "stuck") {
            corrections.clear();
        }
        let mut entry = json!({
            "step_id": self.output.step,
            "approved": decision.approved,
            "reason": decision.reason,
            "corrections": (!corrections.is_empty()).then_some(&corrections),
            "approver_name": decision.approver_name,
            "approver_id": decision.approver_id,
            "approver_source": decision.approver_source,
            "decided_at": decision.decided_at,
        });
        if decision.verified {
            entry["verified"] = true.into();
        }
        if let Some(about) = &about {
            entry["about"] = about.clone().into();
        }
        let mut update = self.output.update(decision.approved);
        update.insert("reject_reason".into(), json!(decision.reason));
        update.insert(APPROVAL_HISTORY.into(), json!([entry]));
        if let Some(key) = &self.config.answer_key {
            let answer = json!({"approved": decision.approved, "about": about, "reason": decision.reason});
            update.insert(key.clone(), answer);
        }
        update.extend(corrections);
        update
    }
}

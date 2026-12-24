use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::interrupt::{Decision, Resume, Waiting};
use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::Suspension;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use serde::Deserialize;

use crate::notify::{NotifySpec, SuspensionNotifier};
use crate::outcome::{Outcome, Output};
use crate::{fields, template};

/// State key with every decision of the run, in order.
const HISTORY: &str = "approval_history";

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
            Some(Resume::Decision(decision)) => Ok(NodeOutcome::Done(self.record(&ctx.state, decision))),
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
        let mut update = Object::new();
        if let Some(spec) = &self.config.notify {
            let at = Suspension::of(ctx);
            update = self.notifier.approval(at, spec).await;
        }
        // A route or template that reads the key while the run waits again
        // must not see the previous round's approval.
        if ctx.state.get(&self.output.key).is_some_and(carrier_expr::truthy) {
            update.insert(self.output.key.clone(), false.into());
        }
        Waiting::approval(payload.collect()).suspend_with(update, None)
    }

    fn record(&self, state: &Object, decision: Decision) -> Object {
        let corrections = decision.corrections;
        let mut history = state.get(HISTORY).and_then(Value::as_array).cloned().unwrap_or_default();
        history.push(json!({
            "step_id": self.output.step,
            "approved": decision.approved,
            "reason": decision.reason,
            "corrections": (!corrections.is_empty()).then_some(&corrections),
            "approver_name": decision.approver_name,
            "approver_id": decision.approver_id,
            "approver_source": decision.approver_source,
            "decided_at": decision.decided_at,
        }));
        let mut update = self.output.update(decision.approved);
        update.insert("reject_reason".into(), json!(decision.reason));
        update.insert(HISTORY.into(), history.into());
        update.extend(corrections);
        update
    }
}

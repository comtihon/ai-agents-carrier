use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::interrupt::{Resume, Waiting};
use carrier_core::ports::{DataSourceCall, DataSources};
use carrier_core::step::{BuildContext, MovedOutput, Step, StepType, StepTypeInfo};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeOutcome};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::approvals::{new_case_id, ApprovalCase, ApprovalService, CaseStatus, ChangePlan, NewCase, Surface};
use crate::effects::{EffectKey, Effects};
use crate::outcome::{Outcome, Output};
use crate::{fields, template};

/// State key naming the approval case behind the last destructive call.
const CASE_KEY: &str = "_approval_case_id";

/// `data_source`: one operation of a registered data source. A destructive one
/// waits for an approval first.
pub struct DataSource {
    sources: Arc<dyn DataSources>,
    approvals: Option<Arc<ApprovalService>>,
    effects: Effects,
}

impl DataSource {
    /// `approvals`: `None` when the deployment switched the gate off.
    pub fn new(sources: Arc<dyn DataSources>, approvals: Option<Arc<ApprovalService>>, effects: Effects) -> Self {
        Self { sources, approvals, effects }
    }
}

/// What the step leaves in state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ResultMode {
    /// A reference; the records stay in the store.
    #[default]
    Auto,
    /// The records, for a route condition or a request body built from them.
    Ram,
}

#[derive(Debug, Deserialize)]
struct Config {
    #[serde(default)]
    source: String,
    #[serde(default)]
    operation: String,
    #[serde(default, deserialize_with = "fields::object")]
    params: Object,
    /// Records to collect; unset = all of them.
    #[serde(default, deserialize_with = "fields::count")]
    limit: Option<u64>,
    #[serde(default, deserialize_with = "fields::keyword")]
    result_mode: ResultMode,
    #[serde(default, deserialize_with = "fields::flag")]
    ignore_errors: bool,
}

#[async_trait]
impl StepType for DataSource {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "data_source", label: "Data Source", integration: None, trigger: false }
    }

    fn moved_output(&self, step: &Step) -> Option<MovedOutput> {
        let config: Config = step.parse().ok()?;
        (!config.ignore_errors).then(|| Output::of(step).error_ends_run())
    }

    fn build(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        Ok(Arc::new(DataSourceNode {
            output: Output::of(step),
            config: step.parse()?,
            workflow_id: ctx.workflow.id.clone(),
            sources: Arc::clone(&self.sources),
            approvals: self.approvals.clone(),
            effects: self.effects.clone(),
        }))
    }
}

struct DataSourceNode {
    output: Output,
    config: Config,
    workflow_id: String,
    sources: Arc<dyn DataSources>,
    approvals: Option<Arc<ApprovalService>>,
    effects: Effects,
}

/// What a suspended step remembers.
#[derive(Serialize, Deserialize)]
struct Held {
    case_id: String,
}

enum Gate {
    /// Nothing to ask about.
    Open,
    Decided(ApprovalCase),
    Wait(ApprovalCase),
}

#[async_trait]
impl Node for DataSourceNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        let resume = Resume::of(&ctx)?;
        match self.step(&ctx, resume).await {
            Ok(outcome) => Ok(outcome),
            Err(error) => self.output.failed_unless(self.config.ignore_errors, &ctx, error),
        }
    }
}

impl DataSourceNode {
    async fn step(&self, ctx: &NodeContext, resume: Option<Resume>) -> Result<NodeOutcome> {
        let call = DataSourceCall {
            source: self.config.source.clone(),
            operation: self.config.operation.clone(),
            params: template::deep_object(&self.config.params, &ctx.state),
            limit: self.config.limit,
            inline: self.config.result_mode == ResultMode::Ram,
            run_id: ctx.run_id.clone(),
            step_id: ctx.node.clone(),
            workflow_id: self.workflow_id.clone(),
        };
        let gate = match (&self.approvals, resume) {
            (None, _) => Gate::Open,
            (Some(approvals), Some(Resume::Decision(decision))) => {
                let held: Held = serde_json::from_value(ctx.scratch.clone().unwrap_or_default())
                    .map_err(|e| Error::Internal(format!("step '{}' lost its approval case: {e}", ctx.node)))?;
                Gate::Decided(approvals.resolve(&held.case_id, &decision).await?)
            }
            (Some(approvals), _) => self.gate(ctx, approvals, &call).await?,
        };
        let case = match gate {
            Gate::Open => None,
            Gate::Wait(case) => {
                let scratch = json!(Held { case_id: case.id.clone() });
                // Nobody was asked: a veto skips the call, it does not reject the run.
                let waiting = Waiting::Approval { payload: case.interrupt_payload(), rejection_continues: case.held };
                return Ok(waiting.suspend_with(Object::new(), Some(scratch)));
            }
            Gate::Decided(case) if case.status != CaseStatus::Approved => {
                let reason = if case.reason.is_empty() { "rejected" } else { &case.reason };
                return Ok(NodeOutcome::Done(self.output.update(json!({
                    "skipped": true, "reason": reason, "approval_case_id": case.id, "affected_rows": case.affected_rows,
                }))));
            }
            Gate::Decided(case) => Some(case),
        };
        let Some(case) = case else {
            return Ok(NodeOutcome::Done(self.output.update(self.sources.call(call).await?)));
        };
        let result = self.call_once(ctx, &case.id, call).await?;
        let mut update = self.output.update(result);
        update.insert(CASE_KEY.into(), case.id.into());
        Ok(NodeOutcome::Done(update))
    }

    async fn gate(&self, ctx: &NodeContext, approvals: &ApprovalService, call: &DataSourceCall) -> Result<Gate> {
        if !self.sources.is_destructive(&call.source, &call.operation).await? {
            return Ok(Gate::Open);
        }
        let info = self.sources.describe(&call.source, &call.operation, &call.workflow_id).await?;
        let plan: ChangePlan = serde_json::from_value(self.sources.preview(call.clone()).await?)
            .map_err(|e| Error::Internal(format!("unreadable preview of '{}': {e}", call.operation)))?;
        // Being asked about calls that change nothing teaches people to click
        // Approve.
        if plan.affected_rows < 1 {
            return Ok(Gate::Open);
        }
        // Recorded first: a crash right after the case is opened must find it.
        let id = async { Ok(new_case_id().into()) };
        let id = self.effects.once(&EffectKey::of(ctx, "approval-case"), id).await?;
        let mut case = approvals
            .open(NewCase {
                id: id.as_str().map(str::to_owned),
                surface: Surface::Workflow,
                workflow_id: call.workflow_id.clone(),
                run_id: ctx.run_id.clone(),
                step_id: Some(ctx.node.clone()),
                source: call.source.clone(),
                operation: call.operation.clone(),
                info,
                params: call.params.clone(),
                plan,
                ..NewCase::default()
            })
            .await?;
        if case.is_vetoable(Utc::now()) {
            case = approvals.hold(case).await?;
        }
        Ok(if case.held || case.status == CaseStatus::Pending { Gate::Wait(case) } else { Gate::Decided(case) })
    }

    /// Make an approved call. One approval is one call: when an earlier
    /// execution was cut off in the middle of it, nobody knows whether it went
    /// through, and rows addressed by position may be different ones by now.
    /// Without a record of the start there is no call.
    async fn call_once(&self, ctx: &NodeContext, case_id: &str, call: DataSourceCall) -> Result<Value> {
        let key = EffectKey::of(ctx, &format!("call:{case_id}"));
        match self.effects.recall(&key).await? {
            Some(earlier) if earlier["done"] == true => return Ok(earlier["result"].clone()),
            Some(_) => {
                return Err(Error::Conflict(format!(
                    "step '{}' was interrupted while '{}.{}' was running, so the call may already have taken effect. \
                     It was not repeated: check the data source, then run the step again",
                    ctx.node, call.source, call.operation
                )));
            }
            None => self.effects.record(&key, json!({ "done": false })).await?,
        }
        let result = self.sources.call(call).await;
        let noted = match &result {
            Ok(value) => self.effects.record(&key, json!({ "done": true, "result": value })).await,
            Err(_) => self.effects.forget(&key).await,
        };
        if let Err(error) = noted {
            tracing::warn!(run = ctx.run_id, step = ctx.node, %error, "cannot record the end of a destructive call");
        }
        result
    }
}

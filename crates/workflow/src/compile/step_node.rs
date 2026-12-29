//! What all steps have in common, so that no step type deals with it: the
//! `when` guard, stored outputs, secrets, and failures reported by an agent.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::interrupt::{Resume, APPROVAL_HISTORY};
use carrier_core::step::Step;
use carrier_core::{Object, Value};
use carrier_expr::truthy;
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_net::mask::masker;

use crate::outputs::{named_keys, Origin, OutputRef, Reads, StepOutputs};
use crate::trace::Tracer;

/// State key: a person rejected an approval and nothing has paused the run
/// since. A run that ends like this is `rejected`. In state, so that it
/// survives a restart.
pub(crate) const REJECTED: &str = "_rejected";
/// Set beside a resume value that is a refusal ending the run.
const ENDS_RUN: &str = "ends_run";

/// Mark `refusal` as ending the run as `rejected` once it gets to its end.
pub(crate) fn ending_rejection(refusal: Resume) -> Value {
    let mut value = refusal.into_value();
    if let Some(fields) = value.as_object_mut() {
        fields.insert(ENDS_RUN.into(), true.into());
    }
    value
}

pub(crate) struct StepNode {
    step_id: String,
    step_type: String,
    /// A state key, not an expression.
    when: Option<String>,
    max_loops: Option<u32>,
    reads: Reads,
    inner: Arc<dyn Node>,
    outputs: Option<Arc<StepOutputs>>,
    tracer: Tracer,
}

impl StepNode {
    /// `implicit`: keys read without being named in the definition; `None`
    /// when the step may read any.
    pub(super) fn new(
        step: &Step,
        inner: Arc<dyn Node>,
        implicit: Option<Vec<String>>,
        outputs: Option<Arc<StepOutputs>>,
        tracer: Tracer,
    ) -> Self {
        let reads = implicit.map_or(Reads::All, |implicit| {
            let mut keys = named_keys(step);
            keys.extend(implicit);
            Reads::Keys(keys)
        });
        Self {
            step_id: step.id.clone(),
            step_type: step.kind.clone(),
            when: step.when.clone().filter(|w| !w.is_empty()),
            max_loops: None,
            reads,
            inner,
            outputs,
            tracer,
        }
    }

    /// Fail when the step does something more often than this in one run.
    pub(super) fn at_most(mut self, max_loops: Option<u32>) -> Self {
        self.max_loops = max_loops;
        self
    }

    /// Ignore `when`: for a caller that evaluated it as a condition.
    pub(crate) fn unguarded(mut self) -> Self {
        self.when = None;
        self
    }

    /// Whether the guard, a state key, is unset or falsy. Only that key is
    /// loaded: what a skipped step would read may be large. A step that has
    /// begun its work is not skipped any more.
    async fn skips(&self, ctx: &NodeContext) -> Result<bool, NodeError> {
        let begun = ctx.resume.is_some() || ctx.scratch.is_some();
        let Some(key) = self.when.as_ref().filter(|_| !begun) else { return Ok(false) };
        let Some(value) = ctx.state.get(key) else { return Ok(true) };
        Ok(match (&self.outputs, OutputRef::of(value)) {
            (Some(outputs), Some(reference)) => !truthy(&outputs.value(&reference).await?),
            _ => !truthy(value),
        })
    }

    /// Earlier versions stored the approvals of a run like any output. Nothing
    /// can be appended to a reference: the first new entry brings them back.
    async fn with_stored_approvals(&self, stored: Option<&OutputRef>, update: &mut Object) -> Result<(), NodeError> {
        let (Some(outputs), Some(stored)) = (&self.outputs, stored) else { return Ok(()) };
        if let Some(Value::Array(added)) = update.get_mut(APPROVAL_HISTORY) {
            if let Value::Array(mut all) = outputs.value(stored).await? {
                all.append(added);
                *added = all;
            }
        }
        Ok(())
    }

    async fn store(&self, ctx: &NodeContext, update: Object) -> Result<Object, NodeError> {
        let update = match masker().mask_known(Value::Object(update)) {
            Value::Object(masked) => masked,
            _ => Object::new(),
        };
        let Some(outputs) = &self.outputs else { return Ok(update) };
        let origin =
            Origin { run_id: &ctx.run_id, step_id: &self.step_id, step_type: &self.step_type, visit: ctx.visit };
        Ok(outputs.offload(origin, update).await?)
    }
}

/// Bookkeeping that follows from the value the step was resumed with.
fn note_decision(ctx: &NodeContext, resume: Option<&Resume>, suspends: bool, update: &mut Object) {
    let was_rejected = ctx.state.get(REJECTED).is_some_and(truthy);
    if let Some(Resume::Decision(decision)) = resume {
        if decision.approver_source.as_deref() == Some("slack") {
            if let Some(id) = &decision.approver_id {
                update.insert("_slack_approver_id".into(), id.clone().into());
            }
        }
    }
    let ends_run = ctx.resume.as_ref().is_some_and(|v| v.get(ENDS_RUN) == Some(&Value::Bool(true)));
    if ends_run && !suspends {
        update.insert(REJECTED.into(), true.into());
    } else if suspends && was_rejected {
        update.insert(REJECTED.into(), false.into());
    }
}

/// Errors are stored and shown: hide what they quote.
fn masked(error: NodeError) -> NodeError {
    match error {
        NodeError::Transient(text) => NodeError::Transient(masker().mask_text(&text)),
        NodeError::Fatal(text) => NodeError::Fatal(masker().mask_text(&text)),
        NodeError::CancelRun(text) => NodeError::CancelRun(masker().mask_text(&text)),
    }
}

#[async_trait]
impl Node for StepNode {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        self.execute(ctx).await.map_err(masked)
    }
}

impl StepNode {
    async fn execute(&self, mut ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        if self.skips(&ctx).await? {
            return Ok(NodeOutcome::Skipped);
        }
        if let Some(max) = self.max_loops.filter(|max| ctx.visit > *max) {
            return Err(NodeError::Fatal(format!("step '{}' exceeded max_loops={max}", self.step_id)));
        }
        let resume = Resume::of(&ctx)?;
        if let Some(Resume::AgentFailed { error }) = resume {
            return Err(NodeError::Fatal(error));
        }
        let approvals = ctx.state.get(APPROVAL_HISTORY).and_then(OutputRef::of);
        if let Some(outputs) = &self.outputs {
            ctx.state = Arc::new(outputs.resolve(&self.step_id, &ctx.state, &self.reads).await?);
        }
        let outcome = self.tracer.scope(&ctx.run_id, self.inner.run(ctx.clone())).await?;
        let suspends = matches!(outcome, NodeOutcome::Suspend { .. });
        let finish = async |mut update: Object| {
            note_decision(&ctx, resume.as_ref(), suspends, &mut update);
            self.with_stored_approvals(approvals.as_ref(), &mut update).await?;
            self.store(&ctx, update).await
        };
        Ok(match outcome {
            NodeOutcome::Done(update) => NodeOutcome::Done(finish(update).await?),
            NodeOutcome::Skipped => NodeOutcome::Skipped,
            NodeOutcome::Failed { update, error } => {
                NodeOutcome::Failed { update: finish(update).await?, error: masker().mask_text(&error) }
            }
            NodeOutcome::SoftFailed { update, error } => {
                NodeOutcome::SoftFailed { update: finish(update).await?, error: masker().mask_text(&error) }
            }
            NodeOutcome::Suspend { mut interrupt, update, scratch } => {
                interrupt.payload = masker().mask_known(interrupt.payload);
                let scratch = scratch.map(|scratch| masker().mask_known(scratch));
                NodeOutcome::Suspend { interrupt, update: finish(update).await?, scratch }
            }
            NodeOutcome::Again { after, update, scratch } => {
                NodeOutcome::Again { after, update: finish(update).await?, scratch: masker().mask_known(scratch) }
            }
        })
    }
}

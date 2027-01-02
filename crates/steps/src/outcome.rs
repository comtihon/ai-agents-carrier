//! Turning a step's result into a [`NodeOutcome`]: one place for the ways a
//! step can report a failure.

use carrier_core::step::{MovedOutput, Step};
use carrier_core::{json, Error, Object, Value};
use carrier_graph::{NodeContext, NodeError, NodeOutcome};

pub type Outcome = Result<NodeOutcome, NodeError>;

/// Where a step writes its result, and how often it may be tried.
#[derive(Debug, Clone)]
pub struct Output {
    pub step: String,
    pub key: String,
    max_attempts: u32,
}

impl Output {
    /// `output_key`, else the step id.
    pub fn of(step: &Step) -> Self {
        Self::or(step, step.id.clone())
    }

    /// `output_key`, else `default`.
    pub fn or(step: &Step, default: String) -> Self {
        let key = step.output_key.clone().filter(|k| !k.is_empty()).unwrap_or(default);
        Self { step: step.id.clone(), key, max_attempts: step.retry.as_ref().map_or(1, |r| r.max_attempts) }
    }

    pub fn update(&self, value: impl Into<Value>) -> Object {
        Object::from_iter([(self.key.clone(), value.into())])
    }

    pub fn done(&self, value: impl Into<Value>) -> Outcome {
        Ok(NodeOutcome::Done(self.update(value)))
    }

    /// The step failed. Later steps find the error under its key either way,
    /// if the author `ignored` errors or a fan-in lets them run.
    pub fn failed_unless(&self, ignored: bool, ctx: &NodeContext, error: Error) -> Outcome {
        if !ignored {
            return self.failed(ctx, error);
        }
        let value = json!({ "error": error.to_string() });
        self.soft_failed(ctx, error, value)
    }

    /// For a step that used to go on after any error: who reads that error may
    /// count on it still.
    pub fn error_ends_run(&self) -> MovedOutput {
        let note = format!(
            "but when step '{}' fails, the run ends there. Set `ignore_errors: true` on it if the run is to go on",
            self.step
        );
        MovedOutput { key: self.key.clone(), fields: &["error"], note }
    }

    /// The step failed: the run stops unless a fan-in tolerates it.
    pub fn failed(&self, ctx: &NodeContext, error: Error) -> Outcome {
        let update = self.update(json!({ "error": error.to_string() }));
        self.failed_with(ctx, error, update)
    }

    pub fn failed_with(&self, ctx: &NodeContext, error: Error, update: Object) -> Outcome {
        self.retry(ctx, &error)?;
        tracing::warn!(run = ctx.run_id, step = self.step, %error, "step failed");
        Ok(NodeOutcome::Failed { update, error: error.to_string() })
    }

    /// The step failed but the author chose to go on; `value` is what later
    /// steps see in place of the result.
    pub fn soft_failed(&self, ctx: &NodeContext, error: Error, value: impl Into<Value>) -> Outcome {
        self.retry(ctx, &error)?;
        tracing::warn!(run = ctx.run_id, step = self.step, %error, "step failed; the run goes on");
        Ok(NodeOutcome::SoftFailed { update: self.update(value), error: error.to_string() })
    }

    /// Hand a transient error to the engine while the step's `retry` has
    /// attempts left; only the last one is recorded.
    fn retry(&self, ctx: &NodeContext, error: &Error) -> Result<(), NodeError> {
        if error.is_transient() && ctx.attempt < self.max_attempts {
            return Err(NodeError::transient(error));
        }
        Ok(())
    }
}

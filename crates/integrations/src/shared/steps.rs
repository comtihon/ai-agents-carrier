//! What the step types of the integrations have in common.

use carrier_core::model::WorkflowDefinition;
use carrier_core::step::Step;
use carrier_core::{Error, Object, Result, Value};
use carrier_graph::{NodeContext, NodeError, NodeOutcome};
use serde::{Deserialize, Deserializer};

/// A template field: `null` and `""` read as absent, numbers as their text.
pub fn text_field<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::Null => None,
        Value::String(s) => Some(s).filter(|s| !s.is_empty()),
        other => Some(carrier_expr::python_str(&other)),
    })
}

/// A switch: anything truthy is on.
pub fn flag<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(carrier_expr::truthy(&Value::deserialize(deserializer)?))
}

/// Render an optional template field, trimmed; empty when absent.
pub fn render(template: Option<&String>, state: &Object) -> String {
    template.map(|t| carrier_expr::render(t, state).trim().to_owned()).unwrap_or_default()
}

/// The state key under which a workflow's trigger of type `kind` publishes its
/// event. Steps of the same integration read their defaults there.
pub fn trigger_key(workflow: &WorkflowDefinition, kind: &str, default: &str) -> String {
    let trigger = workflow.steps.iter().find(|s| s.kind == kind);
    let key = trigger.and_then(|s| s.output_key.as_deref()).filter(|k| !k.is_empty());
    key.unwrap_or(default).to_owned()
}

/// How the result of one call to an external system is recorded:
/// `{ok, …facts, result}` or, with `ignore_errors`, `{ok: false, …facts, error}`.
#[derive(Debug, Clone)]
pub struct Recorder {
    /// `github comment`, for messages.
    pub what: String,
    /// Where the record goes.
    pub key: String,
    /// The run goes on after a failure.
    pub ignore_errors: bool,
    attempts: u32,
}

impl Recorder {
    /// A recorder for `step`.
    pub fn new(step: &Step, what: String, ignore_errors: bool) -> Self {
        let attempts = step.retry.as_ref().map_or(1, |r| r.max_attempts);
        Self { what, key: step.output_key_or_id().to_owned(), ignore_errors, attempts }
    }

    /// Store `result` next to the `facts` that say what was asked for.
    pub fn record(&self, ctx: &NodeContext, facts: Object, result: Result<Value>) -> Result<NodeOutcome, NodeError> {
        let ok = result.is_ok();
        let mut record = Object::from_iter([("ok".to_owned(), Value::Bool(ok))]);
        record.extend(facts);
        match result {
            Ok(result) => {
                record.insert("result".into(), result);
                Ok(NodeOutcome::set(self.key.as_str(), record))
            }
            Err(error) => {
                record.insert("error".into(), error.to_string().into());
                self.fail(ctx, error, record)
            }
        }
    }

    /// Report a failure; `record` is what later steps see if the run goes on.
    pub fn fail(&self, ctx: &NodeContext, error: Error, record: Object) -> Result<NodeOutcome, NodeError> {
        let message = format!("{} failed: {error}", self.what);
        tracing::warn!(run = ctx.run_id, step = ctx.node, "{message}");
        let retry = error.is_transient() && ctx.attempt < self.attempts;
        if self.ignore_errors && !retry {
            let update = Object::from_iter([(self.key.clone(), record.into())]);
            return Ok(NodeOutcome::SoftFailed { update, error: message });
        }
        Err(if error.is_transient() { NodeError::Transient(message) } else { NodeError::Fatal(message) })
    }
}

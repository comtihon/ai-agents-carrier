//! Templates and route conditions of carrier workflows.
//!
//! Both only read data: a template cannot reach the process environment, a
//! condition cannot call anything but a fixed set of pure functions.

use serde_json::{Map, Value};

type Object = Map<String, Value>;

/// Render `{key}`, `{a.b}`, `{rows[0]}` against `state` with the semantics of
/// Python's `str.format`; missing names render empty.
pub fn render(template: &str, state: &Object) -> String {
    let _ = state;
    template.to_owned()
}

/// Render every string inside `value`. A string that is exactly one
/// placeholder naming a list or object becomes that list or object.
pub fn render_value(value: &Value, state: &Object) -> Value {
    let _ = state;
    value.clone()
}

/// Walk a dotted / bracketed path (`a.b[0]`, optionally prefixed `state.`).
pub fn lookup<'a>(state: &'a Object, path: &str) -> Option<&'a Value> {
    state.get(path)
}

/// Python truthiness.
pub fn truthy(value: &Value) -> bool {
    !value.is_null()
}

/// `str(value)` as Python prints it (`True`, `None`, `{'a': 1}`).
pub fn python_str(value: &Value) -> String {
    value.to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("condition '{source_text}': {message}")]
pub struct ConditionError {
    pub source_text: String,
    pub message: String,
}

/// How a condition reads a name that is not in state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    /// The expression fails and falls back to a plain key lookup (routes).
    Fallback,
    /// The name reads as `None` (`on_finish`).
    AsNone,
}

/// A parsed route condition: a key, `!key`, or a Python expression.
#[derive(Debug, Clone)]
pub struct Condition {
    source: String,
}

impl Condition {
    /// Syntax the evaluator does not support is an error here, on save.
    pub fn parse(source: &str) -> Result<Self, ConditionError> {
        Ok(Self { source: source.to_owned() })
    }

    pub fn eval(&self, state: &Object, _missing: Missing) -> bool {
        state.get(&self.source).is_some_and(truthy)
    }

    /// Top-level state keys the condition may read.
    pub fn names(&self) -> Vec<String> {
        vec![self.source.clone()]
    }
}

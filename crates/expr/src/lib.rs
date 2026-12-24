//! Templates and route conditions of carrier workflows.
//!
//! Both only read data: a template sees of the process environment what
//! [`allow_env`] was given, a condition cannot call anything but a fixed set of
//! pure functions.
//!
//! Values print and compare as in Python, because existing workflows, prompts
//! and conditions were written against that.

mod condition;
mod format_spec;
mod number;
mod template;
mod value;

use std::sync::{LazyLock, OnceLock};

use serde_json::{Map, Value};

pub use condition::{Condition, ConditionError, Missing};
pub use template::Renderer;

type Object = Map<String, Value>;

static ALLOWED: OnceLock<Renderer> = OnceLock::new();
static NOTHING: LazyLock<Renderer> = LazyLock::new(Renderer::default);

/// Let every template of the process read `env` as `{env.NAME}`. Call once at
/// startup, with what the operator allowed and without secrets: later calls
/// change nothing and return false.
///
/// Process-wide, because definitions are rendered in every crate and all must
/// see the same.
pub fn allow_env(env: impl IntoIterator<Item = (String, String)>) -> bool {
    ALLOWED.set(Renderer::new(env)).is_ok()
}

fn renderer() -> &'static Renderer {
    ALLOWED.get().unwrap_or_else(|| &NOTHING)
}

/// Render `{key}`, `{a.b}`, `{rows[0]}` against `state` with the semantics of
/// Python's `str.format`; missing names render empty. A template with
/// unbalanced braces comes back unchanged.
///
/// `{env.NAME}` renders empty unless [`allow_env`] was given the name.
pub fn render(template: &str, state: &Object) -> String {
    renderer().render(template, state)
}

/// Render every string inside `value`. A string that is exactly one
/// placeholder naming a list or object becomes that list or object, except for
/// a data source result, which is never inlined.
pub fn render_value(value: &Value, state: &Object) -> Value {
    renderer().render_value(value, state)
}

/// Walk a dotted / bracketed path (`a.b[0]`, optionally prefixed `state.`).
/// `None` when a part is missing or null.
pub fn lookup<'a>(state: &'a Object, path: &str) -> Option<&'a Value> {
    template::walk(state, path)
}

/// Python truthiness.
pub fn truthy(value: &Value) -> bool {
    value::Val::from(value).truthy()
}

/// `str(value)` as Python prints it (`True`, `None`, `{'a': 1}`).
pub fn python_str(value: &Value) -> String {
    value::Val::from(value).to_text().into_owned()
}

//! Templates over run state, as step configs use them.

use carrier_core::{Object, Value};

/// Render `{key}` placeholders into a text.
pub fn text(template: &str, state: &Object) -> String {
    carrier_expr::render(template, state)
}

/// [`text`], trimmed; `None` when nothing is left.
pub fn word(template: Option<&str>, state: &Object) -> Option<String> {
    let rendered = text(template?, state);
    let trimmed = rendered.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Render every text inside `value`; a text that is exactly one placeholder
/// naming a list or object becomes that list or object.
pub fn deep(value: &Value, state: &Object) -> Value {
    carrier_expr::render_value(value, state)
}

pub fn deep_object(map: &Object, state: &Object) -> Object {
    map.iter().map(|(key, value)| (key.clone(), deep(value, state))).collect()
}

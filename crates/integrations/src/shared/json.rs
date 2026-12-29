//! Reading loosely typed JSON of external APIs.

use carrier_core::Value;

/// The value as text: strings as they are, numbers and booleans printed,
/// anything else empty.
pub fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

/// The first of `values` that is not empty as text.
pub fn first_text<const N: usize>(values: [&Value; N]) -> String {
    values.into_iter().map(text).find(|t| !t.is_empty()).unwrap_or_default()
}

/// The elements of a list; none for anything else.
pub fn items(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

/// At most `limit` characters.
pub fn cut(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// `a, b, c` or a list of them, trimmed, blanks dropped.
pub fn string_list(value: &Value) -> Vec<String> {
    let parts: Vec<String> = match value {
        Value::Array(list) => list.iter().map(text).collect(),
        other => text(other).split(',').map(str::to_owned).collect(),
    };
    parts.into_iter().map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()).collect()
}

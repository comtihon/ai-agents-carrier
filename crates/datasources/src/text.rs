//! Small text rules shared by messages and templates.

use carrier_core::Value;

/// A string as Python's `repr` prints it; messages of the existing API quote
/// names this way.
pub(crate) fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Names quoted and joined with commas.
pub(crate) fn py_repr_list<S: AsRef<str>>(names: &[S]) -> String {
    names.iter().map(|n| py_repr(n.as_ref())).collect::<Vec<_>>().join(", ")
}

/// Python's name of a JSON value's type.
pub(crate) fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// A value as it reads inside a message.
pub(crate) fn describe(value: &Value) -> String {
    match value {
        Value::String(text) => py_repr(text),
        other => plain(other),
    }
}

/// `str(value)`: how a value is spliced into a template.
pub(crate) fn plain(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => carrier_expr::python_str(other),
    }
}

/// At most `limit` characters, with an ellipsis when something was cut.
pub(crate) fn clip(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

/// Lower-case hex of the SHA-256 digest.
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, data);
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

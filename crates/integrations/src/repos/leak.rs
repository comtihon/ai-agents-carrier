//! Finds credentials somebody wrote into a definition. What is in git cannot
//! be taken back, so such an item stays in carrier.
//!
//! References (`from_config`, `{{ … }}`, names of variables) are fine: they
//! say which secret, not what it is.

use std::borrow::Cow;
use std::sync::LazyLock;

use carrier_core::{Object, Value};
use carrier_net::mask::mask_text;
use regex::Regex;

/// Names whose value is a credential.
const NAMES: &str = r"(?:api[_\-]?key|access[_\-]?key(?:[_\-]?id)?|secret[_\-]?(?:access[_\-]?)?key|private[_\-]?key|signing[_\-]?key|client[_\-]?secret|auth[_\-]?token|token|secret|password|passwd|passphrase|credentials?|authorization)";

static FIELD: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(&format!("(?i){NAMES}$")).ok());

/// `name = "value"`, `"name": "value"`, in code or JSON text.
static ASSIGNED: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(&format!(r#"(?i)[\w\-]*{NAMES}["']?\]?\s*(?::\s*str\s*)?[:=]\s*[bru]?["']([^"'\r\n]{{6,}})["']"#)).ok()
});

/// Credentials the masker of logs does not look for.
static SHAPES: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"glpat-[0-9A-Za-z_\-]{20,}",
        r"|\b[sr]k_live_[0-9A-Za-z]{16,}",
        r"|\bSG\.[0-9A-Za-z_\-]{16,}\.[0-9A-Za-z_\-]{16,}",
        r"|\beyJ[0-9A-Za-z_\-]{10,}\.[0-9A-Za-z_\-]{10,}\.[0-9A-Za-z_\-]{10,}",
        r"|hooks\.slack\.com/services/T[0-9A-Za-z]+/B[0-9A-Za-z]+/[0-9A-Za-z]{16,}",
        r"|-----BEGIN [A-Z ]*PRIVATE KEY-----",
        r"|(?i:\b(?:bearer|basic)\s+[0-9a-z+/_\-.=]{20,})",
    ))
    .ok()
});

/// Text that names a secret instead of being one: a template, a variable, an
/// identifier, a path into the state.
static REFERENCE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:[A-Z][A-Z0-9]*(?:_[A-Z0-9]+)*|[a-z]+\d{0,3}(?:[_.\-](?:[a-z]+\d{0,3}|\d{1,4}))+|[a-z]+|<[^>]*>|\*+|x{3,}|https?://[^\s@]+)$").ok()
});

/// A parameter of a URL whose value comes from elsewhere: a template, or text
/// that code goes on with.
static OPEN_PARAM: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"([?&][\w\-]+)=(?:\{\{[^{}]*\}\}|\$?\{[^{}]*\}|%s|<[^<>]*>|(["'&\s#]|$))"#).ok());

fn matches(pattern: &LazyLock<Option<Regex>>, text: &str) -> bool {
    pattern.as_ref().is_some_and(|p| p.is_match(text))
}

/// Whether the value of a field for credentials is one.
fn is_literal(value: &str) -> bool {
    let value = value.trim();
    let value = ["Bearer ", "bearer ", "Basic ", "basic "].iter().find_map(|p| value.strip_prefix(p)).unwrap_or(value);
    let template = ["{{", "${", "{%", "%(", "$("].iter().any(|mark| value.contains(mark)) || value.starts_with('$');
    // `f"{token}"` and `"{}"`.
    let formatted = value.starts_with('{') && value.ends_with('}');
    // A sentence that explains what to enter.
    let prose = value.split_whitespace().count() > 1;
    value.len() >= 6 && !(template || formatted || prose || matches(&REFERENCE, value))
}

fn in_text(text: &str) -> bool {
    let assigned = |pattern: &Regex| pattern.captures_iter(text).any(|found| is_literal(&found[1]));
    // The masker hides every parameter with such a name, whatever its value.
    let open = OPEN_PARAM.as_ref().map_or(Cow::Borrowed(text), |p| p.replace_all(text, "${1}:${2}"));
    mask_text(&open) != open || matches(&SHAPES, text) || ASSIGNED.as_ref().is_some_and(assigned)
}

fn walk(value: &Value, name: &str, at: &str) -> Option<String> {
    match value {
        Value::Object(fields) => object(fields, at),
        Value::Array(items) => items.iter().enumerate().find_map(|(i, item)| walk(item, name, &format!("{at}[{i}]"))),
        Value::String(text) => {
            if matches(&FIELD, name) && is_literal(text) {
                return Some(at.to_owned());
            }
            if !in_text(text) {
                return None;
            }
            if !text.contains('\n') {
                return Some(at.to_owned());
            }
            let line = text.lines().position(in_text);
            Some(line.map_or_else(|| at.to_owned(), |line| format!("{at}, line {}", line + 1)))
        }
        _ => None,
    }
}

fn object(fields: &Object, at: &str) -> Option<String> {
    fields.iter().find_map(|(name, value)| {
        let at = if at.is_empty() { name.clone() } else { format!("{at}.{name}") };
        walk(value, name, &at)
    })
}

/// Where in a definition there seems to be a credential; never the credential.
pub(super) fn find(document: &Object) -> Option<String> {
    object(document, "")
}

//! Finds the structured answer inside an agent's free text.

use std::sync::LazyLock;

use carrier_core::{Object, Value};
use regex::Regex;

use super::strip_status_lines;
use crate::text::pattern;

static FENCE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?s)```(?:yaml|json)?\s*\n?(.*)\n?\s*```"));

/// The JSON or YAML object in `text` (fenced, or all of it) that has at least
/// one of `fields`.
pub fn extract_fields(text: &str, fields: &[&str]) -> Option<Object> {
    let parse = |text: &str| -> Option<Object> {
        let json = serde_json::from_str(text).ok();
        let value = match json {
            Some(Value::Object(o)) => Some(Value::Object(o)),
            _ => serde_norway::from_str::<Value>(text).ok(),
        };
        match value {
            Some(Value::Object(o)) if fields.iter().any(|k| o.contains_key(*k)) => Some(o),
            _ => None,
        }
    };
    let text = text.trim();
    FENCE.captures(text).and_then(|m| parse(m[1].trim())).or_else(|| parse(text))
}

/// Whether `text` answers with the expected structure; always with none expected.
pub fn has_expected_fields(text: &str, fields: &[&str]) -> bool {
    fields.is_empty() || extract_fields(&strip_status_lines(text), fields).is_some()
}

/// The structured fields of an output that is only `{"result": "text"}`.
pub(super) fn from_result(output: &Object, fields: &[&str]) -> Option<Object> {
    if fields.is_empty() || fields.iter().any(|k| output.contains_key(*k)) {
        return None;
    }
    extract_fields(output.get("result")?.as_str()?, fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_json_and_yaml() {
        for (text, found) in [
            ("```json\n{\"summary\": 1}\n```", true),
            ("Here it is:\n```yaml\nsummary: ok\n```\nbye", true),
            ("summary: ok\nother: 1", true),
            ("{\"summary\": 1}\nSTEP_STATUS: ok", true),
            ("I did it.", false),
            ("{\"other\": 1}", false),
        ] {
            assert_eq!(has_expected_fields(text, &["summary"]), found, "{text}");
        }
        assert!(has_expected_fields("anything", &[]));
    }
}

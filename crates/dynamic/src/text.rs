//! Shortening text for prompts and records.

use carrier_core::Value;

/// The first `max` characters.
pub(crate) fn clip(text: &str, max: usize) -> &str {
    text.char_indices().nth(max).map_or(text, |(end, _)| &text[..end])
}

/// The first `max` characters, saying how many are missing.
pub(crate) fn shorten(text: &str, max: usize) -> String {
    let kept = clip(text, max);
    if kept.len() == text.len() {
        return text.to_owned();
    }
    format!("{kept}... [truncated {} chars]", text[kept.len()..].chars().count())
}

/// `value` as text: a string as it is, anything else as JSON.
pub(crate) fn plain(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_owned)
}

/// `value`, or its beginning as text when it is long.
pub(crate) fn bounded(value: Value, max: usize) -> Value {
    let text = plain(&value);
    if clip(&text, max).len() == text.len() {
        value
    } else {
        shorten(&text, max).into()
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    #[test]
    fn long_values_become_text_that_says_so() {
        assert_eq!(shorten("größe", 3), "grö... [truncated 2 chars]");
        assert_eq!(shorten("größe", 5), "größe");
        assert_eq!(bounded(json!({"a": 1}), 7), json!({"a": 1}));
        assert_eq!(bounded(json!({"a": 1}), 6), json!("{\"a\":1... [truncated 1 chars]"));
    }
}

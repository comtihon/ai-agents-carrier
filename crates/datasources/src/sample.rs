//! Size-capped copies of results, for people, models and references.

use carrier_core::Value;

use crate::text::clip;

/// `value` with every list cut to `items` elements and every string to
/// `chars` characters.
pub(crate) fn shrink(value: &Value, items: usize, chars: usize) -> Value {
    match value {
        Value::Object(fields) => fields.iter().map(|(k, v)| (k.clone(), shrink(v, items, chars))).collect(),
        Value::Array(list) => list.iter().take(items).map(|v| shrink(v, items, chars)).collect(),
        Value::String(text) => Value::String(clip(text, chars)),
        other => other.clone(),
    }
}

/// What an editor shows of a response.
pub(crate) fn editor_sample(value: &Value) -> Value {
    shrink(value, 3, 500)
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    #[test]
    fn lists_and_strings_are_cut_at_any_depth() {
        let value = json!({"rows": [{"text": "abcdef", "ids": [1, 2, 3]}, 2, 3], "n": 1.5});
        assert_eq!(shrink(&value, 2, 3), json!({"rows": [{"text": "abc…", "ids": [1, 2]}, 2], "n": 1.5}));
    }
}

//! The part of JSON Schema that messages and responses are checked against.

use crate::{Object, Value};

fn has_type(value: &Value, expected: &str) -> bool {
    match expected {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    }
}

/// Why `value` does not match `schema`, to be put after its name ("is missing
/// required key 'id'"); `None` when it does. `type_name` words the type found.
///
/// Only the top-level type, required keys and property types count; null
/// passes for any property, and an unknown type for anything.
pub fn mismatch(value: &Value, schema: &Object, type_name: impl Fn(&Value) -> &'static str) -> Option<String> {
    if let Some(expected) = schema.get("type").and_then(Value::as_str).filter(|t| !has_type(value, t)) {
        return Some(format!("is {}, expected {expected}", type_name(value)));
    }
    let object = value.as_object()?;
    let required = schema.get("required").and_then(Value::as_array).into_iter().flatten();
    if let Some(key) = required.filter_map(Value::as_str).find(|key| !object.contains_key(*key)) {
        return Some(format!("is missing required key '{key}'"));
    }
    schema.get("properties")?.as_object()?.iter().find_map(|(key, spec)| {
        let (value, expected) = (object.get(key)?, spec.get("type")?.as_str()?);
        let wrong = !value.is_null() && !has_type(value, expected);
        wrong.then(|| format!("key '{key}' is {}, expected {expected}", type_name(value)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    #[test]
    fn checks_types_and_required_keys() {
        let schema = json!({"type": "object", "required": ["id"], "properties": {
            "id": {"type": "integer"}, "tags": {"type": "array"}, "odd": "ignored", "new": {"type": "uuid"}}});
        for (value, expected) in [
            (json!({"id": 1, "tags": null, "odd": 1, "new": 2, "more": {}}), None),
            (json!([]), Some("is odd, expected object")),
            (json!({"tags": 1}), Some("is missing required key 'id'")),
            (json!({"id": 1.5}), Some("key 'id' is odd, expected integer")),
        ] {
            assert_eq!(mismatch(&value, schema.as_object().unwrap(), |_| "odd").as_deref(), expected);
        }
        assert_eq!(mismatch(&json!([1]), &Object::new(), |_| "odd"), None);
    }
}

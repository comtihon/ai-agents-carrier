//! Caller inputs: declared defaults, types and required values.

use carrier_core::{json, Error, Object, Result, Value};

use crate::model::{OperationDefinition, ParamSpec, ParamType};
use crate::text::describe;

/// Fill defaults, coerce numbers and booleans, then require what is required.
///
/// Covers every operation of a call at once, so a missing input of an upstream
/// operation fails before any request is made.
pub(crate) fn prepare(ops: &[&OperationDefinition], mut params: Object) -> Result<Object> {
    for spec in ops.iter().flat_map(|op| &op.params) {
        fill(spec, &mut params)?;
    }
    for op in ops {
        let absent = |p: &&ParamSpec| p.required && params.get(&p.name).is_none_or(Value::is_null);
        let missing: Vec<&str> = op.params.iter().filter(absent).map(|p| p.name.as_str()).collect();
        if !missing.is_empty() {
            return Err(Error::Invalid(format!(
                "Operation '{}' is missing required param(s): {}",
                op.name,
                missing.join(", ")
            )));
        }
    }
    Ok(params)
}

fn fill(spec: &ParamSpec, params: &mut Object) -> Result<()> {
    let given = params.get(&spec.name).filter(|v| !v.is_null());
    let value = match given {
        Some(value) => value,
        None if spec.default.is_null() => return Ok(()),
        None => &spec.default,
    };
    let value = match spec.kind {
        ParamType::Number => number(&spec.name, value)?,
        ParamType::Boolean => Value::Bool(boolean(&spec.name, value)?),
        // Turning anything else into text would hide the mistake.
        ParamType::String | ParamType::Array | ParamType::Object => value.clone(),
    };
    params.insert(spec.name.clone(), value);
    Ok(())
}

fn number(name: &str, value: &Value) -> Result<Value> {
    let parsed = match value {
        Value::Bool(_) => {
            return Err(Error::Invalid(format!("Param '{name}' is declared number but got a boolean")));
        }
        Value::Number(_) => Some(value.clone()),
        Value::String(text) => {
            let text = text.trim();
            let float = || text.parse::<f64>().ok().filter(|n| n.is_finite()).map(|n| json!(n));
            text.parse::<i64>().ok().map(|n| json!(n)).or_else(float)
        }
        _ => None,
    };
    parsed.ok_or_else(|| {
        Error::Invalid(format!("Param '{name}' is declared number but got {}, which is not one", describe(value)))
    })
}

fn boolean(name: &str, value: &Value) -> Result<bool> {
    let parsed = match value {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => match n.as_i64() {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        },
        Value::String(text) => match text.trim().to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    };
    parsed.ok_or_else(|| {
        Error::Invalid(format!("Param '{name}' is declared boolean but got {}, which is not one", describe(value)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(specs: Value, params: Value) -> Result<Value, String> {
        let mut op = OperationDefinition::new("list", "GET");
        op.params = serde_json::from_value(specs).unwrap();
        let Value::Object(params) = params else { panic!("object expected") };
        prepare(&[&op], params).map(Value::Object).map_err(|e| e.to_string())
    }

    #[test]
    fn coerces_only_what_parses_unambiguously() {
        let one = |kind: &str| json!([{"name": "v", "type": kind, "required": false}]);
        for (kind, given, expected) in [
            ("number", json!("5"), json!(5)),
            ("number", json!(" 2.5 "), json!(2.5)),
            ("number", json!(7), json!(7)),
            ("boolean", json!("Yes"), json!(true)),
            ("boolean", json!("off"), json!(false)),
            ("boolean", json!(1), json!(true)),
            ("string", json!(5), json!(5)),
            ("array", json!("a,b"), json!("a,b")),
            ("number", json!(null), json!(null)),
        ] {
            assert_eq!(run(one(kind), json!({"v": given})).unwrap(), json!({"v": expected}), "{kind}");
        }
        for (kind, given, expected) in [
            ("number", json!("many"), "Param 'v' is declared number but got 'many', which is not one"),
            ("number", json!(true), "Param 'v' is declared number but got a boolean"),
            ("boolean", json!("maybe"), "Param 'v' is declared boolean but got 'maybe', which is not one"),
            ("boolean", json!(2), "Param 'v' is declared boolean but got 2, which is not one"),
        ] {
            assert_eq!(run(one(kind), json!({"v": given})).unwrap_err(), expected);
        }
    }

    #[test]
    fn defaults_satisfy_required_params_and_lose_to_the_caller() {
        let specs = json!([{"name": "mode", "default": "RAW"}, {"name": "id"}]);
        assert_eq!(run(specs.clone(), json!({"id": "1"})).unwrap(), json!({"id": "1", "mode": "RAW"}));
        assert_eq!(run(specs.clone(), json!({"id": "1", "mode": "X"})).unwrap()["mode"], "X");
        assert_eq!(run(specs, json!({})).unwrap_err(), "Operation 'list' is missing required param(s): id");
    }
}

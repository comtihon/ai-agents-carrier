//! `success_criteria` of an agent step.

use std::collections::BTreeMap;

use carrier_core::{Object, Value};
use carrier_expr::python_str;
use regex::Regex;
use serde::Deserialize;

/// Checks on the agent's output. A plain string is only text for the
/// meta-LLM. Keys name fields of the agent's output, as `output_mapping` does.
#[derive(Debug, Clone, Default)]
pub struct Criteria {
    /// Must be present and not blank. `None`: every `output_mapping` key.
    pub required: Option<Vec<String>>,
    /// Must be equal; texts are compared without regard to case.
    equals: Object,
    matches: Vec<(String, Regex)>,
    /// What the meta-LLM is asked to judge by.
    pub text: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<Value>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    required: Option<OneOrMany>,
    equals: Option<Object>,
    matches: Option<BTreeMap<String, Value>>,
    llm: Option<Value>,
    description: Option<Value>,
}

impl Criteria {
    /// The error is a definition mistake, without the step's name.
    pub fn parse(value: Option<&Value>) -> Result<Self, String> {
        let fields = match value {
            None | Some(Value::Null) => return Ok(Self::default()),
            Some(Value::String(text)) => {
                return Ok(Self { text: Some(text.clone()).filter(|t| !t.is_empty()), ..Self::default() })
            }
            Some(object @ Value::Object(_)) => Fields::deserialize(object)
                .map_err(|e| format!("success_criteria: {e} (keys: required, equals, matches, llm)"))?,
            Some(_) => return Err("success_criteria must be a string (meta-LLM) or a mapping".into()),
        };
        let matches = fields.matches.unwrap_or_default().into_iter().map(|(key, source)| {
            match Regex::new(&python_str(&source)) {
                Ok(regex) => Ok((key, regex)),
                Err(e) => Err(format!("success_criteria.matches.{key}: invalid pattern ({e})")),
            }
        });
        Ok(Self {
            required: fields.required.map(|r| match r {
                OneOrMany::One(key) => vec![key],
                OneOrMany::Many(keys) => keys.iter().map(python_str).collect(),
            }),
            equals: fields.equals.unwrap_or_default(),
            matches: matches.collect::<Result<_, _>>()?,
            text: fields.llm.or(fields.description).filter(carrier_expr::truthy).map(|v| python_str(&v)),
        })
    }

    /// What does not hold for `output`.
    pub fn violations(&self, output: &Object) -> Vec<String> {
        let null = Value::Null;
        let get = |key: &str| output.get(key).unwrap_or(&null);
        let required = self.required.iter().flatten().filter(|k| is_blank(get(k)));
        let mut problems: Vec<String> = required.map(|k| format!("'{k}' is missing or empty")).collect();
        for (key, want) in &self.equals {
            let got = get(key);
            if !same(got, want) {
                problems.push(format!("'{key}' is {}, expected {}", repr(got), repr(want)));
            }
        }
        for (key, regex) in &self.matches {
            let text = if get(key).is_null() { String::new() } else { python_str(get(key)) };
            if !regex.is_match(&text) {
                problems.push(format!("'{key}' does not match '{regex}'"));
            }
        }
        problems
    }
}

fn same(got: &Value, want: &Value) -> bool {
    match (got, want) {
        (Value::String(a), Value::String(b)) => a.trim().to_lowercase() == b.trim().to_lowercase(),
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        _ => got == want,
    }
}

fn repr(value: &Value) -> String {
    match value {
        Value::String(s) => format!("'{s}'"),
        other => python_str(other),
    }
}

/// Whether a value says nothing: empty, or a placeholder for "no output".
pub fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => matches!(s.trim(), "" | "(no output)" | "None" | "null"),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::Bool(_) | Value::Number(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn check(criteria: Value, output: Value) -> Vec<String> {
        Criteria::parse(Some(&criteria)).unwrap().violations(output.as_object().unwrap())
    }

    #[test]
    fn violations() {
        let criteria =
            json!({"required": ["pr_url"], "equals": {"verdict": "PASS", "n": 1}, "matches": {"pr_url": "/pull/\\d+"}});
        assert!(
            check(criteria.clone(), json!({"pr_url": "https://x/pull/3", "verdict": " pass ", "n": 1.0})).is_empty()
        );
        assert_eq!(
            check(criteria, json!({"pr_url": "", "verdict": "fail", "n": 1})),
            [
                "'pr_url' is missing or empty",
                "'verdict' is 'fail', expected 'PASS'",
                "'pr_url' does not match '/pull/\\d+'"
            ]
        );
        assert!(check(json!("reads well"), json!({})).is_empty());
        assert_eq!(check(json!({"required": "a"}), json!({"a": "(no output)"})), ["'a' is missing or empty"]);
    }

    #[test]
    fn definition_errors() {
        for (criteria, says) in [
            (json!(["a"]), "must be a string"),
            (json!({"require": ["a"]}), "unknown field `require`"),
            (json!({"matches": {"a": "("}}), "success_criteria.matches.a: invalid pattern"),
            (json!({"equals": "x"}), "success_criteria"),
        ] {
            let error = Criteria::parse(Some(&criteria)).unwrap_err();
            assert!(error.contains(says), "{error}");
        }
    }
}

//! Compares templates and conditions with values computed by the Python
//! implementation (3.12) and stored in `cases/python.json`:
//!
//! * `values`: expression, `str([expression])` (null when it raises);
//! * `conditions`: condition, result, result with missing names as `None`;
//! * `templates`: template, rendered value, `render_safe(strict_spec=True)`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use carrier_expr::{Condition, Missing, Renderer};
use serde_json::{Map, Value};

struct Cases {
    state: Map<String, Value>,
    all: Value,
}

fn cases() -> Cases {
    let all: Value = serde_json::from_str(include_str!("cases/python.json")).unwrap();
    Cases { state: all["state"].as_object().unwrap().clone(), all }
}

impl Cases {
    fn rows(&self, kind: &str) -> impl Iterator<Item = (&str, &Value, &Value)> {
        self.all[kind].as_array().unwrap().iter().map(|row| (row[0].as_str().unwrap(), &row[1], &row[2]))
    }
}

fn assert_all(differences: Vec<String>) {
    assert!(differences.is_empty(), "{} differences\n{}", differences.len(), differences.join("\n"));
}

/// A Python literal for `text`.
fn literal(text: &str) -> String {
    let mut out = String::from("'");
    for c in text.chars() {
        match c {
            '\\' | '\'' => out.extend(['\\', c]),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out + "'"
}

#[test]
fn expressions_compute_what_python_computes() {
    let cases = cases();
    let mut differences = Vec::new();
    for (expression, expected, _) in cases.rows("values") {
        let result = Condition::parse(expression).and_then(|_| {
            // A trailing comma makes a tuple only outside the list.
            let inner = if expression.ends_with(',') { format!("({expression})") } else { expression.to_owned() };
            let text = expected.as_str().unwrap_or_default();
            Condition::parse(&format!("str([{inner}]) == {}", literal(text)))
        });
        match result.and_then(|c| c.try_eval(&cases.state, Missing::Fallback)) {
            Ok(equal) if equal && expected.is_string() => {}
            Err(_) if expected.is_null() => {}
            other => differences.push(format!("{expression}: Python {expected}, got {other:?}")),
        }
    }
    assert_all(differences);
}

#[test]
fn conditions_hold_when_they_hold_in_python() {
    let cases = cases();
    let mut differences = Vec::new();
    for (source, routes, on_finish) in cases.rows("conditions") {
        let Ok(condition) = Condition::parse(source) else {
            differences.push(format!("{source}: does not parse"));
            continue;
        };
        for (missing, expected) in [(Missing::Fallback, routes), (Missing::AsNone, on_finish)] {
            if condition.eval(&cases.state, missing) != *expected {
                differences.push(format!("{source} ({missing:?}): Python {expected}"));
            }
        }
    }
    assert_all(differences);
}

#[test]
fn templates_render_like_python() {
    let cases = cases();
    let mut differences = Vec::new();
    let strict = Renderer::default().strict_spec();
    for (template, rendered, strictly) in cases.rows("templates") {
        let got = carrier_expr::render_value(&Value::from(template), &cases.state);
        if got != *rendered {
            differences.push(format!("{template:?}: Python {rendered}, got {got}"));
        }
        let got = strict.render(template, &cases.state);
        if got != strictly.as_str().unwrap() {
            differences.push(format!("strict {template:?}: Python {strictly}, got {got:?}"));
        }
    }
    assert_all(differences);
}

//! `proposed_solution`: how an agent that is stuck would go on, for a person to
//! agree to.

use carrier_core::{json, Value};
use carrier_expr::python_str;

use crate::outcome::says_nothing;
use crate::text::shorten;

const MAX_TEXT: usize = 4000;

/// `{do_first, solution, then}`, each a text and empty when the agent said
/// nothing; `None` without a solution.
pub(crate) fn read(value: &Value) -> Option<Value> {
    let parsed;
    let fields = match value {
        Value::Object(fields) => Some(fields),
        Value::String(text) => {
            parsed = serde_json::from_str(text.trim()).ok();
            parsed.as_ref()
        }
        _ => return None,
    };
    let said = |value: &Value| {
        let text = python_str(value);
        (!value.is_null() && !says_nothing(&text)).then(|| shorten(text.trim(), MAX_TEXT))
    };
    let Some(fields) = fields else { return said(value).map(|solution| solution_of("", &solution, "")) };
    let field = |name: &str| fields.get(name).and_then(said).unwrap_or_default();
    let solution = field("solution");
    (!solution.is_empty()).then(|| solution_of(&field("do_first"), &solution, &field("then")))
}

fn solution_of(do_first: &str, solution: &str, then: &str) -> Value {
    json!({ "do_first": do_first, "solution": solution, "then": then })
}

/// What the agent is told when a person agreed.
pub(crate) fn approved(solution: Option<&Value>, reason: Option<&str>) -> String {
    let field = |name: &str| solution.and_then(|s| s[name].as_str()).filter(|text| !text.is_empty());
    let mut told = match field("solution") {
        Some(solution) => format!("A person agreed to your proposed solution. Carry it out: {solution}"),
        None => "A person says that what stopped you is solved. Look at it again and go on.".to_owned(),
    };
    if let Some(first) = field("do_first") {
        told.push_str(&format!("\nThey were asked to do this first, so check it: {first}"));
    }
    if let Some(reason) = reason.map(str::trim).filter(|reason| !reason.is_empty()) {
        told.push_str(&format!("\nThey add: {reason}"));
    }
    told + "\nTime has passed: read the current state before you rely on what you saw earlier."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_solution_is_read_however_the_agent_wrote_it() {
        let full = json!({"do_first": "add the key", "solution": "use it", "then": "tests"});
        assert_eq!(read(&full), Some(full.clone()));
        assert_eq!(read(&json!(full.to_string())), Some(full));
        assert_eq!(read(&json!(" hold 1.9 ")), Some(solution_of("", "hold 1.9", "")));
        let partly = json!({"solution": "hold 1.9", "do_first": "none", "then": null});
        assert_eq!(read(&partly), Some(solution_of("", "hold 1.9", "")));
        for nothing in [json!(null), json!(""), json!("n/a"), json!([]), json!(true), json!({}), json!({"then": "x"})] {
            assert_eq!(read(&nothing), None, "{nothing}");
        }
    }
}

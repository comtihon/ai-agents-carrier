//! Which steps read a field of another step's output that this version does
//! not store. Only the report on stored definitions uses this.

use carrier_core::model::WorkflowDefinition;
use carrier_core::step::{MovedOutput, Step};
use carrier_core::Value;

/// The steps that read a field of `output`, each with what to change.
pub(super) fn readers<'a>(workflow: &'a WorkflowDefinition, output: &MovedOutput) -> Vec<(&'a str, String)> {
    let steps = workflow.steps.iter().chain(&workflow.on_finish);
    let read = steps.filter_map(|step| {
        let texts = texts(step);
        let read = output.fields.iter().filter(|field| texts.iter().any(|text| reads(text, &output.key, field)));
        let read: Vec<String> = read.map(|field| format!("{}.{field}", output.key)).collect();
        let message = format!("reads {}, which is not stored any more: {}", read.join(", "), output.instead);
        (!read.is_empty()).then_some((step.id.as_str(), message))
    });
    read.collect()
}

/// Everything in a step that can hold a template, a condition or code.
fn texts(step: &Step) -> Vec<&str> {
    fn collect<'a>(value: &'a Value, into: &mut Vec<&'a str>) {
        match value {
            Value::String(text) => into.push(text),
            Value::Array(items) => items.iter().for_each(|item| collect(item, into)),
            Value::Object(fields) => fields.values().for_each(|value| collect(value, into)),
            _ => {}
        }
    }
    let routes = step.routes.iter().flatten().filter_map(|route| route.when.as_deref());
    let mut found: Vec<&str> = step.when.as_deref().into_iter().chain(routes).collect();
    step.config.values().for_each(|value| collect(value, &mut found));
    found
}

fn in_name(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether `text` takes `field` from the state key `key`, in any of the ways
/// templates, conditions and Python have: `key.field`, `key['field']`,
/// `key.get('field')`, `state['key']['field']`.
fn reads(text: &str, key: &str, field: &str) -> bool {
    text.match_indices(key).any(|(at, _)| {
        let whole = !text[..at].ends_with(in_name);
        let rest = text[at + key.len()..].trim_start_matches(['\'', '"', ')', ']', '?']);
        let rest = ["[", ".get(", "."].iter().find_map(|access| rest.strip_prefix(access));
        let name = rest.map(|rest| rest.trim_start_matches(['\'', '"'])).and_then(|rest| rest.strip_prefix(field));
        whole && name.is_some_and(|after| !after.starts_with(in_name))
    })
}

#[cfg(test)]
mod tests {
    use super::reads;

    #[test]
    fn every_way_to_read_a_field_is_found() {
        for (text, expected) in [
            ("Deploy to {answers.corrections.0}", true),
            ("answers['corrections']['0'] == 'yes'", true),
            ("answers.get(\"corrections\", {})", true),
            ("x = state[\"answers\"][\"corrections\"]", true),
            ("state.get('answers').get('corrections')", true),
            ("{answers.0}", false),
            ("{my_answers.corrections}", false),
            ("{answers.corrections_total}", false),
            ("the answers. corrections follow", false),
            ("answers", false),
        ] {
            assert_eq!(reads(text, "answers", "corrections"), expected, "{text}");
        }
    }
}

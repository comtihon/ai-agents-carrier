//! The JSON Schema of a decision, for providers that can enforce one.
//!
//! Within what all of them accept: every key is listed, no recursion, no
//! numeric or length limits, no `oneOf`, and optional fields instead of
//! unions with `null`. [`super::Check`] judges what a schema cannot say.

use carrier_core::{json, Value};

use super::ActionKind;
use crate::config::JobCategory;

pub(super) fn decision(bypass: bool) -> Value {
    use ActionKind::{AddJobs, Answer, AskHuman, Fail, Finish, Message, NeedsHuman, Remove, Rewind, UpdateJob};
    let human = if bypass { NeedsHuman } else { AskHuman };
    let kinds = [AddJobs, UpdateJob, Rewind, Remove, Answer, Message, human, Finish, Fail].map(ActionKind::name);
    let text = json!({ "type": "string" });
    let texts = json!({ "type": "array", "items": text });
    let flag = json!({ "type": "boolean" });
    let job = json!({
        "type": "object",
        "properties": {
            "id": text,
            "category": { "type": "string", "enum": JobCategory::ALL.map(JobCategory::name) },
            "agent_id": text,
            "title": text,
            "prompt": text,
            "depends_on": texts,
            "owns": texts,
            "datasources": texts,
        },
        "required": ["id", "category", "agent_id", "title", "prompt", "depends_on", "owns", "datasources"],
        "additionalProperties": false,
    });
    let changes = json!({
        "type": "object",
        "properties": {
            "prompt": text,
            "title": text,
            "agent_id": text,
            "depends_on": texts,
            "owns": texts,
            "datasources": texts,
        },
        "additionalProperties": false,
    });
    let action = json!({
        "type": "object",
        "properties": {
            "kind": { "type": "string", "enum": kinds },
            "text": text,
            "job_id": text,
            "job_ids": texts,
            "jobs": { "type": "array", "items": job },
            "changes": changes,
            "interrupt": flag,
            "restart": flag,
        },
        "required": ["kind", "text"],
        "additionalProperties": false,
    });
    json!({
        "type": "object",
        "properties": { "summary": text, "actions": { "type": "array", "items": action } },
        "required": ["summary", "actions"],
        "additionalProperties": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dag::UPDATABLE;

    #[test]
    fn it_lists_what_a_decision_can_have() {
        let schema = decision(true);
        let action = &schema["properties"]["actions"]["items"]["properties"];
        let mut fields: Vec<&String> = action.as_object().unwrap().keys().collect();
        let written = json!(super::super::MetaAction::new(ActionKind::Finish));
        let mut known: Vec<&String> = written.as_object().unwrap().keys().collect();
        fields.sort();
        known.sort();
        assert_eq!(fields, known);
        let mut changes: Vec<&str> =
            action["changes"]["properties"].as_object().unwrap().keys().map(String::as_str).collect();
        let mut updatable = UPDATABLE.to_vec();
        changes.sort_unstable();
        updatable.sort_unstable();
        assert_eq!(changes, updatable);
        let kinds =
            |bypass| decision(bypass)["properties"]["actions"]["items"]["properties"]["kind"]["enum"].to_string();
        assert!(kinds(true).contains("needs_human") && !kinds(true).contains("ask_human"));
        assert!(kinds(false).contains("ask_human") && !kinds(false).contains("needs_human"));
    }
}

//! Answers `session/request_permission` when no person is there to ask.

use std::collections::BTreeSet;

use carrier_core::{json, Object, Value};
use carrier_expr::python_str;

/// What an agent may not do, although its adapter asks.
#[derive(Debug, Clone, Default)]
pub struct PermissionPolicy {
    blocked_commands: Vec<String>,
    /// ACP tool kinds (`edit`, `execute`, …), lower case.
    reject_kinds: BTreeSet<String>,
}

fn strings(options: &Object, key: &str) -> Vec<String> {
    let list = options.get(key).and_then(Value::as_array).into_iter().flatten();
    list.map(python_str).filter(|s| !s.is_empty()).collect()
}

impl PermissionPolicy {
    /// `blocked_commands` of the setup and of `agent_input`, and
    /// `agent_input.reject_tool_kinds`.
    pub fn new(blocked: &[String], agent_input: &Object) -> Self {
        let own = strings(agent_input, "blocked_commands");
        Self {
            blocked_commands: blocked.iter().cloned().chain(own).filter(|c| !c.is_empty()).collect(),
            reject_kinds: strings(agent_input, "reject_tool_kinds").iter().map(|k| k.to_lowercase()).collect(),
        }
    }

    pub fn blocked_commands(&self) -> &[String] {
        &self.blocked_commands
    }

    fn rejects(&self, call: &Value) -> bool {
        let kind = call["kind"].as_str().unwrap_or_default().to_lowercase();
        if self.reject_kinds.contains(&kind) {
            return true;
        }
        let input = &call["rawInput"];
        let text = format!("{input} {}", call["title"].as_str().unwrap_or_default());
        self.blocked_commands.iter().any(|command| runs(&text, command))
    }

    /// The answer to a call that is not allowed, and its title; `None` when
    /// that is for a person to decide.
    pub fn refuse(&self, params: &Value) -> Option<(Value, String)> {
        let (answer, title) = self.answer(params);
        title.filter(|_| self.rejects(&params["toolCall"])).map(|title| (answer, title))
    }

    /// The answer, and the title of the call when it was refused.
    pub fn answer(&self, params: &Value) -> (Value, Option<String>) {
        let call = &params["toolCall"];
        let options = params["options"].as_array().map(Vec::as_slice).unwrap_or_default();
        let first = |kinds: [&str; 2]| kinds.iter().find_map(|kind| options.iter().find(|o| o["kind"] == *kind));
        let rejected = self.rejects(call);
        let choice = if rejected {
            first(["reject_once", "reject_always"])
        } else {
            first(["allow_once", "allow_always"]).or(options.first())
        };
        let answer = match choice {
            Some(option) => json!({ "outcome": { "outcome": "selected", "optionId": option["optionId"] } }),
            None => json!({ "outcome": { "outcome": "cancelled" } }),
        };
        let refused = rejected || choice.is_some_and(|o| o["kind"].as_str().is_some_and(|k| k.starts_with("reject")));
        (answer, refused.then(|| call["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("a tool call").to_owned()))
    }
}

/// Whether `command` stands in `text` as a word of a shell line.
fn runs(text: &str, command: &str) -> bool {
    let before = |c: char| c.is_whitespace() || "\"'/;&|".contains(c);
    let after = |c: char| c.is_whitespace() || "\"';&|".contains(c);
    text.match_indices(command).any(|(at, _)| {
        text[..at].chars().next_back().is_none_or(before) && text[at + command.len()..].chars().next().is_none_or(after)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(input: Value, call: Value, kinds: &[&str]) -> Value {
        let options: Vec<Value> = kinds.iter().map(|k| json!({"optionId": k, "kind": k})).collect();
        let policy = PermissionPolicy::new(&["gh".into()], input.as_object().unwrap());
        policy.answer(&json!({"toolCall": call, "options": options})).0["outcome"].clone()
    }

    #[test]
    fn choices() {
        let all = ["allow_always", "allow_once", "reject_once"];
        let command = |c: &str| json!({"kind": "execute", "rawInput": {"command": c}});
        let picked = |id: &str| json!({"outcome": "selected", "optionId": id});
        for (input, call, kinds, expected) in [
            (json!({}), command("ls"), &all[..], picked("allow_once")),
            (json!({}), command("cd x && gh pr list"), &all[..], picked("reject_once")),
            (json!({}), command("/usr/bin/gh"), &all[..], picked("reject_once")),
            (json!({}), command("ghost ugh gh-x"), &all[..], picked("allow_once")),
            (json!({"blocked_commands": ["rm"]}), command("rm -rf x"), &all[..], picked("reject_once")),
            (json!({"reject_tool_kinds": ["Edit"]}), json!({"kind": "edit"}), &all[..], picked("reject_once")),
            (json!({}), command("gh"), &["allow_once"][..], json!({"outcome": "cancelled"})),
            (json!({}), command("ls"), &["other"][..], picked("other")),
            (json!({}), command("ls"), &[][..], json!({"outcome": "cancelled"})),
        ] {
            assert_eq!(answer(input, call.clone(), kinds), expected, "{call}");
        }
    }

    #[test]
    fn only_what_is_forbidden_is_kept_from_a_person() {
        let policy = PermissionPolicy::new(&["gh".into()], &Object::new());
        let options = json!([{"optionId": "no", "kind": "reject_once"}]);
        let refused = policy.refuse(&json!({"toolCall": {"title": "gh pr"}, "options": options})).unwrap();
        assert_eq!((&refused.0["outcome"]["optionId"], refused.1.as_str()), (&json!("no"), "gh pr"));
        assert_eq!(policy.refuse(&json!({"toolCall": {"title": "rm x"}, "options": options})), None);
    }

    #[test]
    fn a_refusal_names_the_call() {
        let policy = PermissionPolicy::new(&["gh".into()], &Object::new());
        assert_eq!(policy.answer(&json!({"toolCall": {"title": "gh pr"}, "options": []})).1.as_deref(), Some("gh pr"));
        assert_eq!(policy.answer(&json!({"toolCall": {"title": "ls"}, "options": []})).1, None);
    }
}

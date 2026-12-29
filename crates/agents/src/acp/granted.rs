//! Holds a Claude Code session to what carrier granted the agent.
//!
//! Claude Code would add what it finds where it runs: MCP servers and
//! connectors of the person signed in there, and their settings, whose allow
//! rules let commands run without a permission request.

use std::collections::BTreeSet;

use carrier_core::{json, Object, Value};

/// Agents that still get what their machine brings along
/// (`AGENT_MACHINE_ACCESS`): their ids, or `*` for all of them.
#[derive(Debug, Clone, Default)]
pub struct MachineAccess(BTreeSet<String>);

impl MachineAccess {
    pub fn new(agents: impl IntoIterator<Item = String>) -> Self {
        Self(agents.into_iter().collect())
    }

    pub fn allows(&self, agent_id: &str) -> bool {
        self.0.contains("*") || self.0.contains(agent_id)
    }
}

/// `options` of the Claude Agent SDK without MCP servers and settings of the
/// machine, and with `blocked` commands denied. A deny rule holds also where
/// Claude does not ask for permission.
pub(super) fn limit(mut options: Object, blocked: &[String]) -> Object {
    // Servers are granted by add-ons and arrive in `session/new`.
    options.remove("mcpServers");
    options.insert("strictMcpConfig".into(), true.into());
    // `user` and `local` are the machine's; `project` belongs to the repository.
    let sources = match options.get("settingSources").and_then(Value::as_array) {
        Some(named) if !named.iter().any(|source| source == "project") => json!([]),
        _ => json!(["project"]),
    };
    options.insert("settingSources".into(), sources);
    let own = options.get("disallowedTools").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut denied = own;
    for rule in blocked.iter().map(|command| Value::from(format!("Bash({command}:*)"))) {
        if !denied.contains(&rule) {
            denied.push(rule);
        }
    }
    if !denied.is_empty() {
        options.insert("disallowedTools".into(), denied.into());
    }
    options
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limited(options: Value, blocked: &[&str]) -> Value {
        let blocked: Vec<String> = blocked.iter().map(|c| (*c).to_owned()).collect();
        limit(options.as_object().cloned().unwrap(), &blocked).into()
    }

    #[test]
    fn nothing_of_the_machine_is_loaded() {
        let plain = json!({ "strictMcpConfig": true, "settingSources": ["project"] });
        assert_eq!(limited(json!({}), &[]), plain);
        let wider = json!({
            "strictMcpConfig": false, "settingSources": ["user", "project", "local"], "mcpServers": { "mine": {} },
        });
        assert_eq!(limited(wider, &[]), plain, "a definition cannot widen it");
        for narrower in [json!([]), json!(["user"])] {
            assert_eq!(limited(json!({ "settingSources": narrower }), &[])["settingSources"], json!([]));
        }
    }

    #[test]
    fn commands_that_were_not_granted_are_denied() {
        let options = json!({ "disallowedTools": ["Write", "Bash(gh:*)"], "effort": "high" });
        let options = limited(options, &["gh", "kubectl"]);
        assert_eq!(options["disallowedTools"], json!(["Write", "Bash(gh:*)", "Bash(kubectl:*)"]));
        assert_eq!(options["effort"], "high");
    }

    #[test]
    fn agents_named_keep_what_their_machine_has() {
        let some = MachineAccess::new(["a".to_owned()]);
        assert_eq!((some.allows("a"), some.allows("b")), (true, false));
        assert!(MachineAccess::new(["*".to_owned()]).allows("b"));
        assert!(!MachineAccess::default().allows("a"));
    }
}

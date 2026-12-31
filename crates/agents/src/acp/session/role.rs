//! How the system prompt reaches the agent: ACP agents that are known to read
//! it from `_meta` get it there, every other one in its first prompt. Never
//! both ways.

use super::*;

/// What the agents that read their system prompt from `_meta` call themselves,
/// without the npm scope: claude-agent-acp (`_meta.systemPrompt`), its earlier
/// name, and pi-carrier-agent (`_meta.carrier.system_prompt`).
const READ_META: [&str; 3] = ["claude-agent-acp", "claude-code-acp", "pi-carrier-agent"];

/// `name` is what the agent calls itself. Only if it does not say, `configured`
/// counts, its name in the proxy's configuration.
fn reads_meta(name: Option<&str>, configured: Option<&str>) -> bool {
    let known = |name: &str| READ_META.contains(&name.rsplit('/').next().unwrap_or(name));
    match name.filter(|name| !name.is_empty()) {
        Some(name) => known(name),
        None => configured.is_some_and(|name| name == "claude" || known(name)),
    }
}

/// `agent_input.system_prompt_in_prompt`; `None` = not set, carrier decides.
fn forced(option: Option<&Value>) -> Option<bool> {
    match option? {
        Value::Null => None,
        Value::String(text) if text.trim().is_empty() => None,
        Value::String(text) => Some(!text.trim().eq_ignore_ascii_case("false")),
        other => Some(carrier_expr::truthy(other)),
    }
}

impl Session<'_> {
    /// Whether the system prompt goes into the first prompt instead of `_meta`.
    /// Known once the agent is initialized.
    pub(super) fn role_in_prompt(&self) -> bool {
        forced(self.job.task.agent.agent_input.get("system_prompt_in_prompt"))
            .unwrap_or_else(|| !reads_meta(self.agent_name.as_deref(), self.site.acp_agent()))
    }

    /// The first prompt of a new session. One that is continued has the role
    /// in its history.
    pub(super) fn with_role(&self, task: String) -> String {
        let system = &self.job.options.setup.system_prompt;
        if system.is_empty() || !self.role_in_prompt() {
            return task;
        }
        format!("## Your instructions\n{system}\n\n## Your task\n{task}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_an_agent_gives_itself_decides() {
        let cases = [
            (Some("@agentclientprotocol/claude-agent-acp"), None, true),
            (Some("@zed-industries/claude-code-acp"), None, true),
            (Some("pi-carrier-agent"), None, true),
            (Some("@agentclientprotocol/codex-acp"), None, false),
            // Whatever the machine's owner named it.
            (Some("@agentclientprotocol/codex-acp"), Some("claude"), false),
            (Some("pi-acp"), Some("pi"), false),
            (None, Some("claude"), true),
            (Some(""), Some("claude"), true),
            // pi-carrier-agent always says its name: this is another one.
            (None, Some("pi"), false),
            (None, Some("codex"), false),
            (None, None, false),
        ];
        for (name, configured, expected) in cases {
            assert_eq!(reads_meta(name, configured), expected, "{name:?} {configured:?}");
        }
    }

    #[test]
    fn the_option_is_an_override_only_when_it_says_something() {
        let cases = [
            (json!(true), Some(true)),
            (json!("true"), Some(true)),
            (json!(1), Some(true)),
            (json!(false), Some(false)),
            (json!("False"), Some(false)),
            (json!(0), Some(false)),
            (json!(""), None),
            (Value::Null, None),
        ];
        for (option, expected) in cases {
            assert_eq!(forced(Some(&option)), expected, "{option}");
        }
        assert_eq!(forced(None), None);
    }
}

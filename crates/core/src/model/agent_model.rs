//! Where the model of an ACP agent is written.
//!
//! `agent_input.model` is the only place people see. Definitions made before
//! that was so may name it in `acp_config_options`, which every agent was told
//! and which won, in `claude_code_options`, which only Claude Code reads, or in
//! `model`, which only Claude Code was told.

use super::{AgentDefinition, AgentProtocol};
use crate::Value;

const OPTIONS: &str = "acp_config_options";
const CLAUDE_OPTIONS: &str = "claude_code_options";

/// Whether an ACP agent of this name is Claude Code.
pub fn is_claude_code(acp_agent: &str) -> bool {
    acp_agent.to_lowercase().contains("claude")
}

impl AgentDefinition {
    /// The model the agent is told, wherever it is written.
    pub fn model(&self) -> Option<&str> {
        let own = self.agent_input.get("model").and_then(Value::as_str);
        let model = if self.protocol == AgentProtocol::Acp {
            self.named_in(OPTIONS).or(self.named_in(CLAUDE_OPTIONS).filter(|_| self.may_be_claude())).or(own)
        } else {
            own
        };
        model.filter(|model| !model.trim().is_empty())
    }

    fn named_in(&self, options: &str) -> Option<&str> {
        let model = self.agent_input.get(options)?.get("model")?.as_str()?;
        Some(model).filter(|model| !model.trim().is_empty())
    }

    /// Unless it is known to be another one.
    fn may_be_claude(&self) -> bool {
        self.acp_agent.as_deref().filter(|name| !name.is_empty()).is_none_or(is_claude_code)
    }

    fn forget_model_in(&mut self, options: &str) {
        let Some(Value::Object(fields)) = self.agent_input.get_mut(options) else { return };
        fields.shift_remove("model");
        if fields.is_empty() {
            self.agent_input.shift_remove(options);
        }
    }

    /// Write the model the agent runs with in `model`, and nowhere else.
    pub fn unify_model(&mut self) {
        if self.protocol != AgentProtocol::Acp {
            return;
        }
        let claude = self.may_be_claude();
        let named = self.named_in(OPTIONS).or(self.named_in(CLAUDE_OPTIONS).filter(|_| claude));
        let Some(model) = named.map(str::to_owned) else { return };
        self.agent_input.insert("model".into(), model.into());
        self.forget_model_in(OPTIONS);
        if claude {
            self.forget_model_in(CLAUDE_OPTIONS);
        }
    }

    /// [`Self::unify_model`] for a definition from before every agent was told
    /// its `model`. One that was ignored goes, or the agent would change its
    /// model.
    pub fn unify_old_model(&mut self) {
        let ignored = self.protocol == AgentProtocol::Acp && !self.may_be_claude() && self.named_in(OPTIONS).is_none();
        if ignored {
            self.agent_input.shift_remove("model");
        }
        self.unify_model();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    fn agent(acp_agent: Value, input: Value) -> AgentDefinition {
        serde_json::from_value(json!({"id": "a", "protocol": "acp", "acp_agent": acp_agent, "agent_input": input}))
            .unwrap()
    }

    #[test]
    fn the_model_that_ran_is_the_one_that_stays() {
        let both = json!({"model": "a", "acp_config_options": {"model": "b", "fast": true}});
        let cases = [
            (json!("claude"), both.clone(), json!({"model": "b", "acp_config_options": {"fast": true}})),
            (json!("codex"), both, json!({"model": "b", "acp_config_options": {"fast": true}})),
            (json!("codex"), json!({"acp_config_options": {"model": "b"}}), json!({"model": "b"})),
            (json!("claude"), json!({"model": "a"}), json!({"model": "a"})),
            (json!(null), json!({"model": "a"}), json!({"model": "a"})),
            // It was told nothing.
            (json!("codex"), json!({"model": "a", "x": 1}), json!({"x": 1})),
            (
                json!("claude"),
                json!({"model": "a", "claude_code_options": {"model": "c", "maxTurns": 3}}),
                json!({"model": "c", "claude_code_options": {"maxTurns": 3}}),
            ),
            (
                json!("claude"),
                json!({"claude_code_options": {"model": "c"}, "acp_config_options": {"model": "b"}}),
                json!({"model": "b"}),
            ),
            (
                json!("codex"),
                json!({"claude_code_options": {"model": "c"}}),
                json!({"claude_code_options": {"model": "c"}}),
            ),
        ];
        for (name, input, expected) in cases {
            let mut agent = agent(name.clone(), input.clone());
            agent.unify_old_model();
            assert_eq!(json!(agent.agent_input), expected, "{name} {input}");
            let again = agent.clone();
            agent.unify_model();
            assert_eq!(agent, again);
        }
    }

    #[test]
    fn a_new_definition_keeps_the_model_of_any_agent() {
        let mut codex = agent(json!("codex"), json!({"model": "a"}));
        codex.unify_model();
        assert_eq!(codex.model(), Some("a"));
        let mut other: AgentDefinition = serde_json::from_value(
            json!({"id": "a", "agent_input": {"model": "a", "acp_config_options": {"model": "b"}}}),
        )
        .unwrap();
        other.unify_old_model();
        assert_eq!((other.model(), other.agent_input.len()), (Some("a"), 2));
    }
}

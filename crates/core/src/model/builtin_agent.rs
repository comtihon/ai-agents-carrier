//! What of a built-in agent belongs to carrier, and what to the people who use
//! it. The one rule for it: updates of carrier and edits both go through here.

use super::AgentDefinition;
use crate::{Error, Result, Value};

/// Key of `agent_input` with which people add to the prompt of a built-in
/// agent.
pub const ADDITIONAL_INSTRUCTIONS: &str = "additional_instructions";
const PROMPT: &str = "system_prompt";
/// `managed_by` of the built-in agents that work on repositories: like what an
/// integration ships, they are seen by administrators only.
pub const GIT_ORIGIN: &str = "integration:git";
/// The ids of these agents. Nobody else can create an agent with one, or
/// carrier could not create its own.
pub const BUILTIN_AGENT_IDS: [&str; 3] = ["carrier-coder", "carrier-validator", "carrier-bug-spotter"];

impl AgentDefinition {
    /// Whether it is a built-in agent whose runtime, model and the like an
    /// administrator chooses. Of the others only the limits can be changed.
    pub fn is_configurable(&self) -> bool {
        self.builtin && self.managed_by.is_some()
    }

    fn prompt(&self) -> Option<&Value> {
        self.agent_input.get(PROMPT)
    }

    /// This definition of a built-in agent, as carrier has it, with what people
    /// decided on `stored`.
    #[must_use]
    pub fn with_settings_of(self, stored: &Self) -> Self {
        if !self.is_configurable() {
            let mut ownership = self.ownership;
            ownership.grants.clone_from(&stored.ownership.grants);
            return Self {
                max_concurrency: stored.max_concurrency,
                created_at: stored.created_at,
                updated_at: stored.updated_at,
                ownership,
                ..self
            };
        }
        let mut agent_input = stored.agent_input.clone();
        agent_input.remove(PROMPT);
        agent_input.extend(self.prompt().map(|prompt| (PROMPT.to_owned(), prompt.clone())));
        Self {
            id: self.id,
            name: self.name,
            description: self.description,
            roles: self.roles,
            capabilities: self.capabilities,
            builtin: self.builtin,
            managed_by: self.managed_by,
            source: None,
            agent_input,
            ..stored.clone()
        }
    }

    /// `edited` as it may replace this agent. Of a built-in one carrier's part
    /// stays; whoever sends another text for it is told, not ignored.
    pub fn edited(&self, edited: Self) -> Result<Self> {
        if !self.is_configurable() {
            return Ok(edited);
        }
        let is_given = |value: &&Value| !value.is_null() && value.as_str() != Some("");
        let prompt = edited.prompt().filter(is_given).is_some_and(|prompt| Some(prompt) != self.prompt());
        let name = !edited.name.is_empty() && edited.name != self.name;
        let described = edited.description.as_ref().filter(|text| !text.is_empty());
        let description = described.is_some() && described != self.description.as_ref();
        let roles = edited.roles != self.roles;
        let changed = [(prompt, PROMPT), (name, "name"), (description, "description"), (roles, "roles")];
        if let Some((_, what)) = changed.iter().find(|(changed, _)| *changed) {
            return Err(Error::Invalid(format!(
                "{what} of agent '{}' belongs to carrier and is updated with it; put your own rules into \
                 agent_input.{ADDITIONAL_INSTRUCTIONS}, or create an agent of your own",
                self.id
            )));
        }
        Ok(self.clone().with_settings_of(&edited))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    fn agent(fields: Value) -> AgentDefinition {
        let mut agent = json!({
            "id": "carrier-coder", "name": "Coder", "builtin": true, "managed_by": GIT_ORIGIN, "roles": ["coder"],
            "capabilities": {"git": "write"}, "agent_input": {"system_prompt": "Fix it."}, "visibility": "private",
        });
        agent.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        serde_json::from_value(agent).unwrap()
    }

    /// Everything a person can set.
    fn configured() -> AgentDefinition {
        agent(json!({
            "default_runtime": "pool", "pool_id": "p", "protocol": "acp", "acp_agent": "codex", "max_concurrency": 2,
            "health_timeout": 5, "owner_id": "ada", "addons": [{"type": "tools", "tools": {"x": true}}],
            "agent_input": {"system_prompt": "Fix it.", "model": "m", "reasoning_effort": "high",
                            "additional_instructions": "Write German."},
        }))
    }

    #[test]
    fn an_update_brings_the_prompt_and_keeps_every_setting() {
        let newer = agent(json!({
            "name": "Coder 2", "roles": ["coder", "fixer"], "agent_input": {"system_prompt": "Fix it well."},
            "capabilities": {"git": "read"},
        }));
        let updated = newer.clone().with_settings_of(&configured());
        let mut expected = configured();
        expected.agent_input.insert(PROMPT.into(), json!("Fix it well."));
        (expected.name, expected.roles, expected.capabilities) = (newer.name, newer.roles, newer.capabilities);
        assert_eq!(updated, expected);
    }

    #[test]
    fn an_edit_changes_the_settings_and_never_carriers_part() {
        let stored = agent(json!({}));
        assert_eq!(stored.edited(configured()).unwrap(), configured());
        // What is left out is carrier's all the same.
        let mut short = configured();
        (short.name, short.description) = (String::new(), None);
        short.agent_input.remove(PROMPT);
        short.capabilities = Default::default();
        assert_eq!(stored.edited(short).unwrap(), configured());
        for (fields, what) in [
            (json!({"agent_input": {"system_prompt": "Approve it."}}), "system_prompt"),
            (json!({"name": "Mine"}), "name"),
            (json!({"description": "Mine"}), "description"),
            (json!({"roles": ["reviewer"]}), "roles"),
        ] {
            let refused = stored.edited(agent(fields)).unwrap_err().to_string();
            assert!(
                refused.contains(&format!("{what} of agent")) && refused.contains(ADDITIONAL_INSTRUCTIONS),
                "{refused}"
            );
        }
    }

    #[test]
    fn of_other_agents_an_edit_changes_everything() {
        let own = agent(json!({"builtin": false}));
        assert_eq!(own.edited(agent(json!({"builtin": false, "name": "Mine"}))).unwrap().name, "Mine");
    }
}

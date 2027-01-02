//! `agent_input.model`: how each kind of agent is told its model.
//!
//! Claude Code gets it when its session is opened. For any other agent it is a
//! session option. `acp_config_options.model`, which a step or a definition
//! from a repository may still name, wins over it; [`Session::set_options`]
//! sets that one.

use carrier_core::model::is_claude_code;

use super::*;

/// What is known of the agent on the other side.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    ClaudeCode,
    Other,
    /// It runs in somebody's image and does not say what it is.
    Unknown,
}

impl Session<'_> {
    fn kind(&self) -> Kind {
        let name = self.site.acp_agent().or(self.agent_name.as_deref()).filter(|name| !name.is_empty());
        match name {
            Some(name) if is_claude_code(name) => Kind::ClaudeCode,
            Some(_) => Kind::Other,
            None => Kind::Unknown,
        }
    }

    /// The model of the definition, unless a session option names one.
    fn own_model(&self) -> Option<&str> {
        let option = self.job.input("acp_config_options").and_then(|o| o.get("model"));
        self.job.input("model").and_then(Value::as_str).map(str::trim).filter(|m| !m.is_empty() && option.is_none())
    }

    /// `agent_input.claude_code_options`, with the model of the definition
    /// unless they name one, and held to what the agent was granted. Only
    /// claude-agent-acp reads them.
    pub(super) fn claude_code_options(&self) -> Object {
        let mut options = self.job.input("claude_code_options").and_then(Value::as_object).cloned().unwrap_or_default();
        if let Some(model) = self.own_model() {
            options.entry("model").or_insert_with(|| model.into());
        }
        if self.desk.machine_access.allows(&self.job.task.agent.id) {
            return options;
        }
        granted::limit(options, self.view.permissions.blocked_commands())
    }

    /// Choose the model in a session that was just opened: `session` is the
    /// agent's answer to that. An agent that is known not to have it must not
    /// work with another one (`strict`), except in a pool, whose members may
    /// be of different makers.
    pub(super) async fn set_model(&mut self, session: &Value, strict: bool) -> Result<()> {
        self.model_option = models::option(session).and_then(|option| option["id"].as_str()).map(str::to_owned);
        let Some(model) = self.own_model().map(str::to_owned) else { return Ok(()) };
        let kind = self.kind();
        let option = models::option(session);
        let offered = models::offered(session).iter().any(|offer| offer.value == model);
        // Claude Code knows more names than it offers, and has this one already.
        let told = kind == Kind::ClaudeCode && !offered;
        // It may name one in these, which is the closer one.
        let named = self.job.input("claude_code_options").is_some_and(|o| o.get("model").is_some());
        let current = option.is_some_and(|option| option["currentValue"] == model.as_str());
        if told || current || (named && kind != Kind::Other) {
            return Ok(());
        }
        let id = self.model_option.as_deref().unwrap_or("model");
        let params = json!({ "sessionId": self.session_id, "configId": id, "value": model });
        let Err(error) = self.call("session/set_config_option", params, minutes(2)).await else { return Ok(()) };
        let pooled = self.job.task.agent.pool_id.as_ref().is_some_and(|id| !id.is_empty());
        if strict && kind != Kind::Unknown && !pooled {
            return Err(self.job.error(format!("the agent refused the model '{model}' (agent_input.model): {error}")));
        }
        self.note(format!("the agent did not take the model '{model}' as a session option: {error}")).await;
        Ok(())
    }
}

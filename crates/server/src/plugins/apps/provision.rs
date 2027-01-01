//! What a kind of app needs in carrier: agents without tools, on the runtimes
//! the approver picked, and the workflows that use them.

use std::sync::{Arc, OnceLock};

use carrier_auth::access::ScopeRequest;
use carrier_core::model::{AgentDefinition, AgentProtocol, BrainAccess, Caller, RuntimeKind, WorkflowDefinition};
use carrier_core::{json, Error, Object, Result, Value};
use serde::Deserialize;

use super::model::ConnectedApp;
use crate::app::Services;

/// Every kind of tool call an ACP agent may ask permission for.
const TOOL_KINDS: [&str; 10] =
    ["read", "edit", "delete", "move", "search", "execute", "think", "fetch", "switch_mode", "other"];
/// Options of the source agent that decide how it is reached or which account
/// it uses. What it may do is not taken over.
const KEPT_INPUT: [&str; 6] =
    ["acp_auth_method", "acp_config_options", "model", "runner_wait_s", "pool_grace_s", "pool_wait_s"];

#[derive(Deserialize)]
pub struct Kind {
    pub kind: String,
    pub name: String,
    system_prompt: String,
    workflows: Vec<Template>,
}

#[derive(Deserialize)]
struct Template {
    key: String,
    #[serde(flatten)]
    definition: Object,
}

fn kinds() -> &'static [Kind] {
    static KINDS: OnceLock<Vec<Kind>> = OnceLock::new();
    KINDS.get_or_init(|| [include_str!("immich.json")].iter().filter_map(|t| serde_json::from_str(t).ok()).collect())
}

pub fn kind(name: &str) -> Result<&'static Kind> {
    let found = kinds().iter().find(|kind| kind.kind == name);
    found.ok_or_else(|| Error::BadRequest(format!("carrier does not know apps of kind '{name}'")))
}

/// Whether an app can work with a copy of `agent`.
fn is_usable(agent: &AgentDefinition) -> bool {
    agent.protocol == AgentProtocol::Acp && matches!(agent.default_runtime, RuntimeKind::Runner | RuntimeKind::Pool)
}

impl Kind {
    /// `source` as the app gets it: the same machine and account, without
    /// tools, data or memory.
    fn agent(&self, app_id: &str, source: &AgentDefinition) -> AgentDefinition {
        let kept = source.agent_input.iter().filter(|(key, _)| KEPT_INPUT.contains(&key.as_str()));
        let mut input: Object = kept.map(|(key, value)| (key.clone(), value.clone())).collect();
        input.insert("system_prompt".into(), self.system_prompt.clone().into());
        input.insert("reject_tool_kinds".into(), json!(TOOL_KINDS));
        // Claude Code offers no built-in tool, and loads no settings, MCP
        // servers or memory of the machine's user.
        input.insert("claude_code_options".into(), json!({ "tools": [], "settingSources": [] }));
        let label = if source.name.is_empty() { &source.id } else { &source.name };
        AgentDefinition {
            id: format!("{app_id}-{}", source.id),
            name: format!("{label} for {}", self.name),
            description: Some(format!("{label} without tools, for the connected app {app_id}")),
            agent_input: input,
            addons: Vec::new(),
            brain_access: BrainAccess::None,
            builtin: false,
            capabilities: Default::default(),
            source: None,
            ownership: Default::default(),
            created_at: None,
            updated_at: None,
            ..source.clone()
        }
    }

    fn workflow(&self, app_id: &str, template: &Template, agent_id: &str) -> Result<WorkflowDefinition> {
        let mut definition = template.definition.clone();
        definition.insert("id".into(), format!("{app_id}-{}", template.key).into());
        for step in definition.get_mut("steps").and_then(Value::as_array_mut).into_iter().flatten() {
            step["agent_id"] = agent_id.into();
        }
        serde_json::from_value(definition.into()).map_err(Error::internal)
    }

    /// Create it all as `caller`, or nothing.
    pub async fn provision(
        &self,
        services: &Arc<Services>,
        caller: &Caller,
        app: &mut ConnectedApp,
        sources: &[String],
    ) -> Result<()> {
        let mut agents: Vec<AgentDefinition> = Vec::new();
        for id in sources {
            let source = services.agents.get(caller, id).await?;
            if !is_usable(&source) {
                let why =
                    format!("Agent '{id}' cannot work for an app: it needs a connected machine or a runtime pool");
                return Err(Error::BadRequest(why));
            }
            let agent = self.agent(&app.id, &source);
            if agents.iter().all(|known| known.id != agent.id) {
                agents.push(agent);
            }
        }
        let Some(first) = agents.first().map(|agent| agent.id.clone()) else {
            return Err(Error::BadRequest("Choose at least one agent for the app".into()));
        };
        let made = self.create(services, caller, app, agents, &first).await;
        if made.is_err() {
            remove(services, app).await;
        }
        made
    }

    async fn create(
        &self,
        services: &Arc<Services>,
        caller: &Caller,
        app: &mut ConnectedApp,
        agents: Vec<AgentDefinition>,
        first: &str,
    ) -> Result<()> {
        let scope = ScopeRequest { visibility: Some(carrier_core::model::Visibility::Private), team_id: None };
        for agent in agents {
            let agent = services.agents.create(caller, agent, &scope).await?;
            app.agents.push(agent.id.clone());
            app.made_agents.push(agent.id);
        }
        for template in &self.workflows {
            let mut workflow = self.workflow(&app.id, template, first)?;
            services.definitions.prepare(caller, &mut workflow).await?;
            let workflow = services.workflows.create(caller, workflow, &scope).await?;
            app.workflows.push(workflow.id.clone());
            app.made_workflows.push(workflow.id);
        }
        services.scheduler.workflows_changed();
        Ok(())
    }
}

/// Delete what was made for the app. Something else that uses one of its
/// agents by now keeps it.
pub async fn remove(services: &Arc<Services>, app: &ConnectedApp) {
    for id in &app.made_workflows {
        if let Err(error) = services.workflows.delete(&Caller::System, id).await {
            tracing::warn!(app = app.id, workflow = id, %error, "a workflow of a disconnected app stays");
        }
    }
    for id in &app.made_agents {
        if let Err(error) = services.agents.delete(&Caller::System, id).await {
            tracing::warn!(app = app.id, agent = id, %error, "an agent of a disconnected app stays");
        }
    }
    services.scheduler.workflows_changed();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_for_an_app_keeps_its_place_and_loses_its_powers() {
        assert_eq!(kinds().len(), 1);
        let source: AgentDefinition = serde_json::from_value(json!({
            "id": "box", "name": "Box", "default_runtime": "runner", "runner_id": "r", "protocol": "acp",
            "acp_agent": "claude", "brain_access": "write", "max_concurrency": 2,
            "addons": [{ "type": "mcp", "servers": { "github": true } }],
            "agent_input": {
                "system_prompt": "Do everything", "acp_config_options": { "model": "sonnet" }, "acp_session_mode": "yolo",
                "claude_code_options": { "tools": ["Bash"] },
            },
        }))
        .unwrap();
        let agent = kind("immich").unwrap().agent("immich-1", &source);
        assert_eq!((agent.id.as_str(), agent.runner_id.as_deref()), ("immich-1-box", Some("r")));
        assert_eq!((agent.brain_access, agent.addons.len(), agent.max_concurrency), (BrainAccess::None, 0, Some(2)));
        assert_eq!(agent.agent_input["claude_code_options"]["tools"], json!([]));
        assert_eq!(agent.agent_input["acp_config_options"]["model"], "sonnet");
        assert!(!agent.agent_input.contains_key("acp_session_mode"));
        assert!(agent.agent_input["system_prompt"].as_str().unwrap().contains("Immich"));
        assert!(kind("other").is_err());
    }
}

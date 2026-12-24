//! How one step uses an agent: where it runs, with which add-ons and options.
//!
//! An agent definition is a role with a default runtime. A step may run it
//! elsewhere; nothing here changes the stored definition.

use carrier_core::model::{AgentAddon, AgentDefinition, AgentProtocol, RuntimeKind};
use carrier_core::{Error, Object, Result, Value};
use serde::{Deserialize, Deserializer, Serialize};

/// The runtime a use selects instead of the agent's own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuntimeSelection {
    /// The agent's own runtime.
    #[default]
    Default,
    Local,
    Docker,
    K8s,
    /// One connected machine; without `acp_agent`, its default agent.
    Runner {
        runner_id: String,
        #[serde(default)]
        acp_agent: Option<String>,
    },
    Pool {
        pool_id: String,
    },
}

impl RuntimeSelection {
    /// `null` and `{}` mean "not chosen".
    pub fn lenient<'de, D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match Option::<Object>::deserialize(d)? {
            Some(fields) if !fields.is_empty() => {
                Self::deserialize(Value::Object(fields)).map_err(serde::de::Error::custom)
            }
            _ => Ok(Self::Default),
        }
    }
}

/// The fields of a step (or of an `agent_pool` entry) that say how it uses
/// its agent. Session options must already be rendered.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AgentUse {
    #[serde(deserialize_with = "RuntimeSelection::lenient")]
    pub runtime: RuntimeSelection,
    /// Older form of `runtime`: `local`, `docker` or `k8s`.
    pub runtime_override: Option<String>,
    pub image_override: Option<String>,
    /// Replace the agent's add-ons of the same type; data sources by source.
    pub addons: Option<Vec<AgentAddon>>,
    pub model: Option<Value>,
    pub reasoning_effort: Option<Value>,
    pub acp_config_options: Option<Object>,
}

impl AgentUse {
    /// `agent` as this use runs it.
    pub fn apply(&self, mut agent: AgentDefinition) -> Result<AgentDefinition> {
        self.apply_runtime(&mut agent);
        if let Some(addons) = self.addons.as_deref().filter(|a| !a.is_empty()) {
            agent.addons = merge_addons(agent.addons, addons);
        }
        if let Some(image) = self.image_override.as_ref().filter(|i| !i.is_empty()) {
            agent.image = Some(image.clone());
        }
        let options = self.session_options();
        if !options.is_empty() {
            if agent.protocol != AgentProtocol::Acp {
                return Err(Error::Invalid(format!(
                    "model / reasoning_effort / acp_config_options apply to ACP agents only; agent '{}' uses protocol \
                     'http-poll'",
                    agent.id
                )));
            }
            match agent.agent_input.entry("acp_config_options").or_insert_with(|| Value::Object(Object::new())) {
                Value::Object(own) => own.extend(options),
                other => *other = Value::Object(options),
            }
        }
        Ok(agent)
    }

    fn apply_runtime(&self, agent: &mut AgentDefinition) {
        // The old override does not move an agent off its machine or pool.
        let connected = matches!(agent.default_runtime, RuntimeKind::Runner | RuntimeKind::Pool);
        let kind = match (&self.runtime, self.runtime_override.as_deref()) {
            (RuntimeSelection::Default, Some("local")) if !connected => RuntimeKind::Local,
            (RuntimeSelection::Default, Some("docker")) if !connected => RuntimeKind::Docker,
            (RuntimeSelection::Default, Some("k8s")) if !connected => RuntimeKind::K8s,
            (RuntimeSelection::Default, _) => return,
            (RuntimeSelection::Local, _) => RuntimeKind::Local,
            (RuntimeSelection::Docker, _) => RuntimeKind::Docker,
            (RuntimeSelection::K8s, _) => RuntimeKind::K8s,
            (RuntimeSelection::Runner { .. }, _) => RuntimeKind::Runner,
            (RuntimeSelection::Pool { .. }, _) => RuntimeKind::Pool,
        };
        agent.default_runtime = kind;
        (agent.runner_id, agent.pool_id) = (None, None);
        match &self.runtime {
            RuntimeSelection::Runner { runner_id, acp_agent } => {
                agent.runner_id = Some(runner_id.clone());
                agent.acp_agent.clone_from(acp_agent);
                agent.protocol = AgentProtocol::Acp;
            }
            RuntimeSelection::Pool { pool_id } => {
                agent.pool_id = Some(pool_id.clone());
                agent.acp_agent = None;
                agent.protocol = AgentProtocol::Acp;
            }
            _ => {}
        }
    }

    /// `model` and `reasoning_effort` over `acp_config_options`. Blank values
    /// (a template whose key is absent) are dropped: the agent's own default
    /// stays in force.
    fn session_options(&self) -> Object {
        let mut options = self.acp_config_options.clone().unwrap_or_default();
        for (name, value) in [("model", &self.model), ("reasoning_effort", &self.reasoning_effort)] {
            if let Some(value) = value {
                options.insert(name.into(), value.clone());
            }
        }
        let keep = |(key, value): (String, Value)| match value {
            Value::Null => None,
            Value::String(s) => Some(s.trim()).filter(|s| !s.is_empty()).map(|s| (key, Value::from(s))),
            other => Some((key, other)),
        };
        options.into_iter().filter(|(k, _)| !k.is_empty()).filter_map(keep).collect()
    }
}

fn merge_addons(base: Vec<AgentAddon>, overrides: &[AgentAddon]) -> Vec<AgentAddon> {
    use AgentAddon::{Datasource, Mcp, Tools, S3};
    let same = |a: &AgentAddon, b: &AgentAddon| match (a, b) {
        (Datasource { source_id: a, .. }, Datasource { source_id: b, .. }) => a == b,
        (Mcp { .. }, Mcp { .. }) | (S3 { .. }, S3 { .. }) | (Tools { .. }, Tools { .. }) => true,
        _ => false,
    };
    let kept = base.into_iter().filter(|a| !overrides.iter().any(|o| same(a, o)));
    kept.chain(overrides.iter().cloned()).collect()
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;
    use crate::testing::agent_with;

    fn apply(agent: Value, usage: Value) -> Result<AgentDefinition> {
        serde_json::from_value::<AgentUse>(usage).unwrap().apply(agent_with("a", agent))
    }

    #[test]
    fn runtime_selection() {
        let on_runner =
            json!({"default_runtime": "runner", "runner_id": "r1", "protocol": "acp", "acp_agent": "claude"});
        for (agent, usage, kind, runner, pool, acp) in [
            (json!({}), json!({"runtime": null}), RuntimeKind::Local, None, None, None),
            (json!({}), json!({"runtime": {}, "runtime_override": "k8s"}), RuntimeKind::K8s, None, None, None),
            (
                on_runner.clone(),
                json!({"runtime_override": "k8s"}),
                RuntimeKind::Runner,
                Some("r1"),
                None,
                Some("claude"),
            ),
            (
                on_runner.clone(),
                json!({"runtime": {"kind": "docker"}}),
                RuntimeKind::Docker,
                None,
                None,
                Some("claude"),
            ),
            (
                on_runner.clone(),
                json!({"runtime": {"kind": "pool", "pool_id": "p"}}),
                RuntimeKind::Pool,
                None,
                Some("p"),
                None,
            ),
            (
                json!({}),
                json!({"runtime": {"kind": "runner", "runner_id": "r2", "acp_agent": "codex"}}),
                RuntimeKind::Runner,
                Some("r2"),
                None,
                Some("codex"),
            ),
        ] {
            let a = apply(agent, usage.clone()).unwrap();
            let got = (a.default_runtime, a.runner_id.as_deref(), a.pool_id.as_deref(), a.acp_agent.as_deref());
            assert_eq!(got, (kind, runner, pool, acp), "{usage}");
        }
        assert!(serde_json::from_value::<AgentUse>(json!({"runtime": {"kind": "runner"}})).is_err());
        assert!(serde_json::from_value::<AgentUse>(json!({"runtime": {"kind": "moon"}})).is_err());
    }

    #[test]
    fn addons_replace_their_own_type_only() {
        let agent = json!({"addons": [
            {"type": "mcp", "servers": {"jira": true}},
            {"type": "datasource", "source_id": "crm", "allowed_operations": ["read"]},
            {"type": "datasource", "source_id": "erp", "allowed_operations": ["read"]},
        ]});
        let addons = json!([{"type": "tools", "tools": {"git": true}}, {"type": "datasource", "source_id": "crm", "allowed_operations": []}]);
        let merged = json!(apply(agent, json!({"addons": addons})).unwrap().addons);
        let types: Vec<_> =
            merged.as_array().unwrap().iter().map(|a| (a["type"].as_str().unwrap(), a["source_id"].as_str())).collect();
        assert_eq!(types, [("mcp", None), ("datasource", Some("erp")), ("tools", None), ("datasource", Some("crm"))]);
    }

    #[test]
    fn session_options_win_unless_blank() {
        let agent = json!({"protocol": "acp", "agent_input": {"acp_config_options": {"model": "a", "mode": "x"}}});
        let options = |usage| apply(agent.clone(), usage).unwrap().agent_input["acp_config_options"].clone();
        assert_eq!(
            options(json!({"model": " b ", "reasoning_effort": "low"})),
            json!({"model": "b", "mode": "x", "reasoning_effort": "low"})
        );
        assert_eq!(options(json!({"model": " ", "reasoning_effort": null})), json!({"model": "a", "mode": "x"}));
        assert_eq!(options(json!({"acp_config_options": {"model": "c"}, "model": "d"}))["model"], "d");
        let error = apply(json!({}), json!({"model": "b"})).unwrap_err().to_string();
        assert!(error.contains("apply to ACP agents only"), "{error}");
        assert!(apply(json!({}), json!({"model": ""})).is_ok());
    }
}

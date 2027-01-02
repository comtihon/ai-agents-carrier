use carrier_core::ports::{ChatAddon, PublishSpec};
use carrier_core::step::Step;
use carrier_core::{Error, Object, Result, Value};
use carrier_expr::{python_str, render, render_value};
use serde::{Deserialize, Deserializer};

use crate::images::ImageRef;
use crate::outcome::{Criteria, OutputPolicy};
use crate::runtimes::Volume;
use crate::setup::access::{check_fallback_app, parse_access, AccessMap};
use crate::setup::{Compression, EnvVar};
use crate::usage::AgentUse;

/// The fields of an agent step; a dynamic step fills one per job.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub agent_id: String,
    #[serde(flatten)]
    pub usage: AgentUse,
    /// State key → key the agent sees; empty = the whole state.
    #[serde(deserialize_with = "pairs")]
    pub input_mapping: Vec<(String, String)>,
    /// Agent key → state key.
    #[serde(deserialize_with = "pairs")]
    pub output_mapping: Vec<(String, String)>,
    /// The agent's whole task instead of the run's request.
    pub user_template: Option<String>,
    /// Pictures shown to the agent with its task: a placeholder that names
    /// [`crate::images::ImageRef`]s in the state.
    pub images: Option<String>,
    pub success_criteria: Option<Value>,
    pub fail_criteria: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub env_vars: Vec<EnvVar>,
    #[serde(deserialize_with = "or_default")]
    pub github_repositories: Vec<String>,
    /// See [`crate::setup::SetupContext::github_read_only`]. Nothing but a
    /// boolean is taken: what cannot be read must not mean "no".
    pub github_read_only: bool,
    /// GitHub App that commits merges which bring workflow files along.
    #[serde(deserialize_with = "text")]
    pub github_fallback_app: Option<String>,
    pub mcp_access: Option<Value>,
    #[serde(deserialize_with = "keyword")]
    pub compression_level: Option<Compression>,
    /// A list, or a placeholder that names one.
    pub brain_write_prefixes: Option<Value>,
    /// The brain a step of gbrain chose, `{plan.brain}`, instead of that of
    /// the workflow's team.
    #[serde(deserialize_with = "text")]
    brain: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub ignore_errors: bool,
    pub on_start_publish: Option<PublishSpec>,
    /// Older name of `image_override`.
    image: Option<String>,
    #[serde(deserialize_with = "whole_number")]
    pub health_timeout: Option<u64>,
    #[serde(deserialize_with = "text")]
    pvc_mount_point: Option<String>,
    #[serde(deserialize_with = "text")]
    pvc_name: Option<String>,
    #[serde(deserialize_with = "text")]
    pvc_ttl: Option<String>,
    #[serde(flatten)]
    pub chat: ChatAddon,
}

fn or_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(d: D) -> Result<T, D::Error> {
    Ok(Option::deserialize(d)?.unwrap_or_default())
}

fn text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(d)?.filter(|t| !t.trim().is_empty()))
}

fn keyword<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Compression>, D::Error> {
    let word = text(d)?.map(|word| Value::String(word.trim().to_lowercase()));
    word.map(Compression::deserialize).transpose().map_err(serde::de::Error::custom)
}

/// The editor sends numbers as text, too.
fn whole_number<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let value = Value::deserialize(d)?;
    Ok(value.as_u64().or_else(|| value.as_str()?.trim().parse().ok()).filter(|n| *n > 0))
}

/// A mapping in the order it was written.
fn pairs<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<(String, String)>, D::Error> {
    let mapping = Option::<Object>::deserialize(d)?.unwrap_or_default();
    Ok(mapping.into_iter().filter(|(_, to)| !to.is_null()).map(|(from, to)| (from, python_str(&to))).collect())
}

impl AgentConfig {
    /// Read and check a step's fields.
    pub fn of(step: &Step) -> Result<Self> {
        let mut config: Self = step.parse()?;
        let invalid = |what: String| Error::Invalid(format!("step '{}' (type={}): {what}", step.id, step.kind));
        if config.agent_id.trim().is_empty() {
            return Err(invalid("needs an `agent_id`".into()));
        }
        if config.usage.image_override.as_ref().is_none_or(String::is_empty) {
            config.usage.image_override = config.image.take();
        }
        if let Some(spec) = &config.on_start_publish {
            spec.validate().map_err(|e| invalid(format!("on_start_publish: {e}")))?;
        }
        config.access().map_err(|e| invalid(e.to_string()))?;
        check_fallback_app(config.github_fallback_app.as_deref(), &config.github_repositories)
            .map_err(|e| invalid(e.to_string()))?;
        config.policy(&step.id, None).map_err(|e| invalid(e.to_string()))?;
        Ok(config)
    }

    /// The step's own limits of the agent's MCP servers.
    pub fn access(&self) -> Result<Option<AccessMap>> {
        self.mcp_access.as_ref().filter(|v| !v.is_null()).map(parse_access).transpose()
    }

    /// How the output is read.
    pub fn policy(&self, step_id: &str, output_key: Option<&str>) -> Result<OutputPolicy> {
        Ok(OutputPolicy {
            step_id: step_id.to_owned(),
            mapping: self.output_mapping.clone(),
            output_key: output_key.filter(|k| !k.is_empty()).map(str::to_owned),
            success: Criteria::parse(self.success_criteria.as_ref()).map_err(Error::Invalid)?,
            fail_criteria: self.fail_criteria.clone().filter(|t| !t.trim().is_empty()),
        })
    }

    pub(super) fn volume(&self) -> Option<Volume> {
        let mount_point = self.pvc_mount_point.clone()?;
        Some(Volume { mount_point, name: self.pvc_name.clone(), ttl: self.pvc_ttl.clone() })
    }

    /// This use of the agent with its session options rendered.
    pub(super) fn rendered_use(&self, state: &Object) -> AgentUse {
        let mut usage = self.usage.clone();
        let texts = [&mut usage.model, &mut usage.reasoning_effort].into_iter().flatten();
        for value in texts.chain(usage.acp_config_options.iter_mut().flat_map(Object::values_mut)) {
            if let Value::String(template) = value {
                *value = render(template, state).into();
            }
        }
        usage
    }

    /// What `images` names in the state.
    pub(super) fn image_refs(&self, state: &Object) -> Result<Vec<ImageRef>> {
        let Some(named) = self.images.as_deref().filter(|text| !text.trim().is_empty()) else { return Ok(Vec::new()) };
        let value = match placeholder(named, state) {
            Some(Value::String(_)) | None => Value::Null,
            Some(Value::Object(one)) => Value::Array(vec![one.into()]),
            Some(other) => other,
        };
        serde_json::from_value::<Option<Vec<ImageRef>>>(value)
            .map(Option::unwrap_or_default)
            .map_err(|e| Error::Invalid(format!("images: {named} is no list of pictures: {e}")))
    }

    /// The team whose brain the agent gets, empty = the global one; `None` = the
    /// workflow's.
    pub(super) fn brain_team(&self, state: &Object) -> Option<String> {
        let brain = render(self.brain.as_deref()?, state).trim().to_owned();
        (!brain.is_empty()).then(|| if brain == "global" { String::new() } else { brain })
    }

    /// The step's own `brain_write_prefixes`; `None` = the workflow's apply.
    pub(super) fn brain_prefixes(&self, state: &Object) -> Option<Vec<String>> {
        let named = self.brain_write_prefixes.as_ref().filter(|v| !v.is_null())?;
        let list = match named {
            Value::String(text) => match placeholder(text, state) {
                Some(Value::Array(list)) => list,
                Some(Value::String(one)) => vec![Value::String(one)],
                Some(_) => Vec::new(),
                None => vec![named.clone()],
            },
            Value::Array(list) => list.clone(),
            _ => Vec::new(),
        };
        let texts = list.into_iter().filter_map(|v| v.as_str().map(str::to_owned));
        Some(texts.filter(|t| !t.trim().is_empty()).collect())
    }
}

/// The value a text that is one `{placeholder}` names; `None` for other texts.
fn placeholder(text: &str, state: &Object) -> Option<Value> {
    let name = text.trim().strip_prefix('{')?.strip_suffix('}')?;
    if name.contains(['{', '}']) {
        return None;
    }
    let mut parts = name.split(['.', '[']).map(|p| p.trim_end_matches(']').trim_matches(['"', '\'']));
    let mut value = state.get(parts.next()?).cloned().unwrap_or_default();
    for part in parts {
        value = match &value {
            Value::Object(fields) => fields.get(part).cloned().unwrap_or_default(),
            Value::Array(items) => part.parse().ok().and_then(|i: usize| items.get(i)).cloned().unwrap_or_default(),
            _ => Value::Null,
        };
    }
    // A template of its own is still a text.
    Some(if value.is_null() { render_value(&Value::String(text.to_owned()), state) } else { value })
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn step(fields: Value) -> Step {
        let mut step = json!({ "id": "s", "type": "claude-agent" });
        step.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        serde_json::from_value(step).unwrap()
    }

    fn config(fields: Value) -> Result<AgentConfig> {
        AgentConfig::of(&step(fields))
    }

    #[test]
    fn mistakes_name_the_step_and_the_field() {
        for (fields, expected) in [
            (json!({}), "needs an `agent_id`"),
            (json!({"agent_id": "a", "runtime": {"kind": "moon"}}), "moon"),
            (json!({"agent_id": "a", "mcp_access": ["jira"]}), "mcp_access must be a mapping"),
            (json!({"agent_id": "a", "mcp_access": {"jira": {"tools": "x"}}}), "mcp_access.jira"),
            (json!({"agent_id": "a", "github_fallback_app": "workflows"}), "needs github_repositories"),
            (
                json!({"agent_id": "a", "github_fallback_app": "{app}", "github_repositories": ["o/r"]}),
                "github_fallback_app: '{app}'",
            ),
            (json!({"agent_id": "a", "success_criteria": {"must": 1}}), "success_criteria"),
            (json!({"agent_id": "a", "on_start_publish": {"topic": ""}}), "on_start_publish: 'topic' is required"),
        ] {
            let error = config(fields).unwrap_err().to_string();
            assert!(error.starts_with("step 's' (type=claude-agent): ") && error.contains(expected), "{error}");
        }
    }

    #[test]
    fn emptied_fields_are_not_set() {
        let config = config(json!({
            "agent_id": "a", "runtime": null, "input_mapping": null, "output_mapping": {"b": "x", "a": "y"},
            "compression_level": "", "health_timeout": "90", "image": "img", "pvc_mount_point": "", "env_vars": null,
            "ignore_errors": null, "mcp_access": null, "addons": null, "slack_channel": "C1",
        }))
        .unwrap();
        assert_eq!(config.output_mapping, [("b".into(), "x".into()), ("a".into(), "y".into())]);
        assert_eq!(config.usage.image_override.as_deref(), Some("img"));
        assert_eq!((config.health_timeout, config.compression_level, config.volume()), (Some(90), None, None));
        assert!(config.chat.attached() && !config.ignore_errors);
    }

    #[test]
    fn pictures_come_from_the_state() {
        let step = config(json!({ "agent_id": "a", "images": "{input.images}" })).unwrap();
        let picture = json!({ "file": "f1", "mime": "image/png" });
        for (images, count) in [(json!([picture, picture]), 2), (picture, 1), (json!(null), 0), (json!([]), 0)] {
            let state = json!({ "input": { "images": images } });
            assert_eq!(step.image_refs(state.as_object().unwrap()).unwrap().len(), count);
        }
        assert_eq!(step.image_refs(&Object::new()).unwrap(), []);
        let state = json!({ "input": { "images": ["data"] } });
        assert!(step.image_refs(state.as_object().unwrap()).is_err());
    }

    #[test]
    fn session_options_and_prefixes_come_from_the_state() {
        let config = config(json!({
            "agent_id": "a", "model": "{mode[model]}", "acp_config_options": {"fast": "{mode[fast]}", "n": 1},
            "brain_write_prefixes": "{item.prefixes}",
        }))
        .unwrap();
        let state = json!({"mode": {"model": "m1", "fast": "off"}, "item": {"prefixes": ["a/", "", 3]}});
        let state = state.as_object().unwrap();
        let usage = config.rendered_use(state);
        assert_eq!(
            (usage.model, usage.acp_config_options),
            (Some(json!("m1")), json!({"fast": "off", "n": 1}).as_object().cloned())
        );
        assert_eq!(config.brain_prefixes(state), Some(vec!["a/".into()]));
        assert_eq!(config.brain_prefixes(&Object::new()), Some(vec![]));
        let fixed = AgentConfig { brain_write_prefixes: Some(json!("wiki/")), ..AgentConfig::default() };
        assert_eq!(fixed.brain_prefixes(state), Some(vec!["wiki/".into()]));
        assert_eq!(AgentConfig::default().brain_prefixes(state), None);
        let state = json!({"plan": {"brain": "t2"}, "other": {"brain": "global"}});
        let brain = |text: &str| {
            let config = AgentConfig { brain: Some(text.into()), ..AgentConfig::default() };
            config.brain_team(state.as_object().unwrap())
        };
        assert_eq!(
            (brain("{plan.brain}"), brain("{other.brain}"), brain(" ")),
            (Some("t2".into()), Some(String::new()), None)
        );
        assert_eq!(AgentConfig::default().brain_team(&Object::new()), None);
    }
}

//! The models an agent on a machine offers, as it said when it last opened a
//! session. Nothing else knows them: they depend on the agent's account.

use carrier_core::ports::KeyValueStore;
use carrier_core::{json, Result, Value};
use serde::{Deserialize, Serialize};

const MODELS: &str = "agent_models";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    pub value: String,
    pub name: String,
}

fn key(runner_id: &str, acp_agent: &str) -> String {
    format!("{runner_id}:{acp_agent}")
}

/// The session option that chooses the model, in the answer to `session/new`
/// or `session/load`.
pub(crate) fn option(session: &Value) -> Option<&Value> {
    let is_model = |option: &&Value| option["id"] == "model" || option["category"] == "model";
    session["configOptions"].as_array()?.iter().find(is_model)
}

/// The models in the answer to `session/new`.
pub(crate) fn offered(session: &Value) -> Vec<Model> {
    let mut found = Vec::new();
    let mut add = |value: &Value, name: &Value| {
        let Some(value) = value.as_str().filter(|v| !v.is_empty()) else { return };
        found.push(Model { value: value.to_owned(), name: name.as_str().unwrap_or(value).to_owned() });
    };
    if let Some(option) = option(session) {
        for entry in option["options"].as_array().into_iter().flatten() {
            match entry["options"].as_array() {
                Some(group) => group.iter().for_each(|one| add(&one["value"], &one["name"])),
                None => add(&entry["value"], &entry["name"]),
            }
        }
    }
    found
}

/// Note what a new session offers. Failing to is no reason to fail the task.
pub(crate) async fn remember(values: &dyn KeyValueStore, runner_id: &str, acp_agent: &str, session: &Value) {
    let models = offered(session);
    if models.is_empty() {
        return;
    }
    if let Err(error) = values.set(MODELS, &key(runner_id, acp_agent), json!(models), None).await {
        tracing::warn!(runner = runner_id, agent = acp_agent, %error, "could not note the models of an agent");
    }
}

/// Empty until the agent worked for carrier once.
pub async fn known(values: &dyn KeyValueStore, runner_id: &str, acp_agent: &str) -> Result<Vec<Model>> {
    let stored = values.get(MODELS, &key(runner_id, acp_agent)).await?;
    Ok(stored.and_then(|value| serde_json::from_value(value).ok()).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use carrier_store::memory::MemoryStore;

    use super::*;

    #[tokio::test]
    async fn models_are_those_of_the_last_session() {
        let values = MemoryStore::new().key_values();
        assert_eq!(known(&values, "r", "claude").await.unwrap(), []);
        let session = json!({ "configOptions": [
            { "id": "mode", "options": [{ "value": "plan", "name": "Plan" }] },
            { "id": "model", "options": [
                { "value": "sonnet", "name": "Sonnet" },
                { "group": "more", "options": [{ "value": "opus" }, { "name": "nothing" }] },
            ] },
        ] });
        remember(&values, "r", "claude", &session).await;
        remember(&values, "r", "claude", &json!({ "sessionId": "s" })).await;
        let model = |value: &str, name: &str| Model { value: value.into(), name: name.into() };
        assert_eq!(known(&values, "r", "claude").await.unwrap(), [model("sonnet", "Sonnet"), model("opus", "opus")]);
        assert_eq!(known(&values, "r", "codex").await.unwrap(), []);
    }
}

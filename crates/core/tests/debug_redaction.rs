//! `Debug` output ends up in logs, so it must not contain credentials.

use carrier_core::integrations::McpIntegration;
use carrier_core::json;
use carrier_core::model::AgentDefinition;
use carrier_core::ports::AgentTask;

const DUMMY: &str = "sk-unit-test-value";

#[test]
fn an_agent_task_shows_names_but_no_values() {
    let agent: AgentDefinition = serde_json::from_value(json!({"id": "coder", "name": "Coder"})).unwrap();
    let task = AgentTask {
        run_id: "r1".into(),
        step_id: "s1".into(),
        agent,
        prompt: String::new(),
        system_prompt: String::new(),
        options: [("env_vars".to_owned(), json!({ "KEY": DUMMY }))].into_iter().collect(),
        mcp_servers: vec![json!({ "headers": [{ "value": DUMMY }] })],
        env: vec![("API_KEY".into(), DUMMY.into())],
        resume_from: None,
    };
    let shown = format!("{task:?}");
    assert!(shown.contains("API_KEY") && shown.contains("coder"), "{shown}");
    assert!(!shown.contains(DUMMY), "{shown}");
}

#[test]
fn an_mcp_integration_hides_arguments_and_url() {
    let server: McpIntegration = serde_json::from_value(json!({
        "name": "files", "args": ["--token", DUMMY], "url": format!("https://h/?key={DUMMY}")
    }))
    .unwrap();
    let shown = format!("{server:?}");
    assert!(shown.contains("files"), "{shown}");
    assert!(!shown.contains(DUMMY), "{shown}");
}

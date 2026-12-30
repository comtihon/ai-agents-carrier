use carrier_core::integrations::LlmIntegration;
use carrier_core::json;

use super::*;
use crate::ports::{Binding, GrantScope};
use crate::testing::{agent_with, GitHub, Granting, Memory, Secrets};

const SECRETS: Secrets = Secrets(&[
    ("JIRA_KEY", "jira-token"),
    ("ANTHROPIC_API_KEY", "sk-ant"),
    ("GH_TOKEN", "gh-secret"),
    ("HUB_TOKEN", "hub"),
]);

fn registry() -> Registry {
    let parse = |v: Value| serde_json::from_value(v).unwrap();
    Registry {
        mcp: serde_json::from_value(json!([
            {"name": "jira", "url": "http://jira/mcp", "api_key_env": "JIRA_KEY", "broker": "direct"},
            {"name": "wiki", "url": "http://wiki/mcp", "auth": "none"},
            {"name": "github", "url": "http://gh/mcp", "auth": "github_app", "git_read": true, "allowed_tools": ["get_*"]},
            {"name": "files", "transport": "stdio", "command": "uvx", "args": ["files-mcp"], "env": {"A": "1"}},
            {"name": "off", "enabled": false, "url": "http://off"},
        ]))
        .unwrap(),
        llms: vec![parse_llm("anthropic", "https://api.anthropic.com"), parse_llm("openai", "https://api.openai.com")],
        tools: parse(json!({
            "gh": {"command": "gh", "env": {"GH_TOKEN": {"from_config": "GH_TOKEN"}, "GITHUB_TOKEN": {"github_app": true, "permissions": {"contents": "read"}}}},
            "uv": {"command": "uvx"},
            "psql": {"command": "psql", "cli_tools": {"q": {"args": ["-c", "{sql}"]}}},
        })),
        forwarded_keys: vec!["HUB_TOKEN".into(), "GH_TOKEN".into()],
        data_sources: true,
        brain_prefixes_allowed: vec!["ops/reports/".into()],
        ..Registry::default()
    }
}

fn parse_llm(name: &str, url: &str) -> LlmIntegration {
    serde_json::from_value(json!({"name": name, "base_url": url, "default_model": "m"})).unwrap()
}

fn agent(fields: Value) -> AgentDefinition {
    agent_with("a", fields)
}

async fn build(agent: &AgentDefinition, ctx: &SetupContext, grants: &Granting) -> AgentSetup {
    let registry = registry();
    let from = Sources { registry: &registry, secrets: &SECRETS, grants, github: &GitHub, memory: &Memory };
    AgentSetup::build(agent, ctx, &OutputPolicy::default(), from).await.unwrap()
}

fn audience(binding: Binding) -> Audience {
    Audience {
        scope: GrantScope { run_id: "r".into(), binding, ..GrantScope::default() },
        base_url: "http://carrier/".into(),
    }
}

fn servers(issued: &Issued) -> Vec<&str> {
    issued.servers.iter().map(|s| s.name.as_str()).collect()
}

#[tokio::test]
async fn nothing_is_granted_by_default() {
    let grants = Granting::default();
    let setup = build(&agent(json!({})), &SetupContext::default(), &grants).await;
    let issued = setup.issue(&grants, &audience(Binding::Bearer)).await;
    assert_eq!(issued.config["mcp_servers"], json!([]));
    assert_eq!(issued.config["tools"], json!([]));
    assert_eq!(issued.config["blocked_commands"], json!(["gh", "psql", "uvx"]));
    // GH_TOKEN belongs to the `gh` tool, so listing it as forwarded is not enough.
    assert_eq!(issued.config["credentials"], json!({"ANTHROPIC_API_KEY": "sk-ant", "HUB_TOKEN": "hub"}));
    assert!(setup.system_prompt.starts_with("## Step result"));
}

#[tokio::test]
async fn direct_servers_and_tools() {
    let grants = Granting::default();
    let agent = agent(json!({"addons": [
        {"type": "mcp", "servers": {"jira": true, "files": true, "wiki": false, "github": true, "off": true, "datasources": true}},
        {"type": "tools", "tools": {"gh": true, "psql": false, "nope": true}},
    ]}));
    let ctx = SetupContext { github_repositories: vec!["o/r".into()], ..SetupContext::default() };
    let issued = build(&agent, &ctx, &grants).await.issue(&grants, &audience(Binding::Bearer)).await;
    assert_eq!(
        issued.config["mcp_servers"],
        json!([
            {"name": "files", "transport": "stdio", "env": {"A": "1"}, "command": ["uvx", "files-mcp"], "prestart_http": true},
            {"name": "jira", "transport": "streamable_http", "env": {}, "url": "http://jira/mcp", "api_key": "jira-token"},
        ])
    );
    assert_eq!(
        issued.config["tools"][0]["env"],
        json!({"GH_TOKEN": "gh-secret", "GITHUB_TOKEN": "ghs [\"o/r\"] {\"contents\":\"read\"}"})
    );
    // `uvx` starts a granted server.
    assert_eq!(issued.config["blocked_commands"], json!(["psql"]));
}

#[tokio::test]
async fn brokered_servers_carry_a_grant_only() {
    let grants = Granting { broker: true, ..Granting::default() };
    let agent = agent(
        json!({"addons": [{"type": "mcp", "servers": {"github": {"permissions": {"contents": "write", "issues": "write"}}}}]}),
    );
    let limits =
        access::parse_access(&json!({"github": {"tools": ["get_issue"], "permissions": {"contents": "read"}}}))
            .unwrap();
    let ctx =
        SetupContext { github_repositories: vec!["o/r".into()], mcp_access: vec![limits], ..SetupContext::default() };
    let fix = WorkflowRef { id: "fix".into(), created_at: None, readonly: true };
    let ctx = SetupContext { github_fallback_app: Some("workflows".into()), workflow: Some(fix), ..ctx };
    let setup = build(&agent, &ctx, &grants).await;
    assert!(setup.system_prompt.contains("read-only over HTTPS: o/r "));
    let binding = Binding::Pod { namespace: "n".into(), release: "rel".into() };
    let issued = setup.issue(&grants, &audience(binding.clone())).await;
    assert_eq!(
        issued.config["mcp_servers"],
        json!([{"name": "github", "transport": "streamable_http", "env": {}, "url": "http://carrier/mcp/proxy/github",
                "api_key": "grant-broker", "brokered": true, "git_credentials": {"host": "github.com"}}])
    );
    assert_eq!(issued.config["credentials"]["ANTHROPIC_BASE_URL"], "http://carrier/llm-proxy/anthropic");
    assert_eq!(issued.config["credentials"]["ANTHROPIC_API_KEY"], "grant-broker");
    let (scope, access) = grants.minted.lock().unwrap()[0].clone();
    assert_eq!(scope.binding, binding);
    assert_eq!(
        access,
        json!({
            "mcp": {"github": ["get_*"]}, "mcp_layers": {"github": [["get_issue"]]},
            "mcp_opts": {"github": {
                "repositories": ["o/r"], "fallback_app": "workflows", "permissions": {"contents": "read"},
                "fallback_app_for": {"id": "fix", "created_at": null, "readonly": true},
            }},
            "llm": {"anthropic": ["*"]},
        })
    );
}

#[tokio::test]
async fn a_failed_grant_withholds_what_needs_it() {
    let agent = agent(json!({"brain_access": "read", "addons": [
        {"type": "mcp", "servers": {"github": true, "wiki": true}},
        {"type": "datasource", "source_id": "crm", "allowed_operations": ["find"]},
    ]}));
    let ctx = SetupContext { brain_access: BrainAccess::Read, ..SetupContext::default() };
    let grants = Granting { broker: true, refuse: true, ..Granting::default() };
    let issued = build(&agent, &ctx, &grants).await.issue(&grants, &audience(Binding::Bearer)).await;
    assert_eq!(servers(&issued), ["wiki"]);
    assert_eq!(issued.config["credentials"], json!({"HUB_TOKEN": "hub"}));
}

#[tokio::test]
async fn narrowed_access_needs_the_broker() {
    let grants = Granting::default();
    let agent = agent(json!({"addons": [{"type": "mcp", "servers": {"jira": {"tools": ["get_*"]}, "wiki": true}}]}));
    let issued =
        build(&agent, &SetupContext::default(), &grants).await.issue(&grants, &audience(Binding::Bearer)).await;
    assert_eq!(servers(&issued), ["wiki"]);
}

#[tokio::test]
async fn a_machine_outside_carrier_gets_no_credential() {
    let grants = Granting::default();
    let agent = agent(json!({"brain_access": "write", "addons": [
        {"type": "mcp", "servers": {"jira": true, "wiki": true}},
        {"type": "tools", "tools": {"gh": true}},
        {"type": "datasource", "source_id": "crm", "allowed_operations": ["find", "find", " "]},
    ]}));
    let ctx = SetupContext {
        brain_access: BrainAccess::Write,
        brain_write_prefixes: vec!["ops/reports/x".into(), "ops".into(), "hr/private".into()],
        env_vars: serde_json::from_value(json!([{"name": "X", "value": 1}, {"name": "Y", "from_config": "HUB_TOKEN"}, {"name": "Z", "from_config": "JIRA_KEY"}])).unwrap(),
        ..SetupContext::default()
    };
    let setup = build(&agent, &ctx, &grants).await;
    assert_eq!(json!(setup.env_vars), json!({"X": "1", "Y": "hub"}));
    let runner = Binding::Runner { runner_id: "rnr".into(), thumbprint: None };
    let issued = setup.issue(&grants, &audience(runner)).await;
    assert_eq!(servers(&issued), ["wiki", "datasources", "brain"]);
    assert_eq!(issued.withheld, ["jira"]);
    let text = Value::Object(issued.config.clone()).to_string();
    for secret in ["jira-token", "gh-secret", "sk-ant", "ghs ", "\"hub\""] {
        assert!(!text.contains(secret), "{secret} leaked");
    }
    assert!(!issued.config.contains_key("env_vars") && !issued.config.contains_key("credentials"));
    let minted: Vec<Value> = grants.minted.lock().unwrap().iter().map(|(_, w)| w.clone()).collect();
    assert_eq!(minted, [json!({"crm": ["find"]}), json!(["write", ["ops/reports/x/"]])]);
}

#[tokio::test]
async fn brain_access_is_the_lower_of_both() {
    let grants = Granting::default();
    for (own, workflow, team, offered) in
        [("write", "read", "t", true), ("read", "none", "t", false), ("read", "read", "off", false)]
    {
        let ctx = SetupContext {
            brain_access: serde_json::from_value(json!(workflow)).unwrap(),
            team_id: Some(team.into()),
            ..SetupContext::default()
        };
        let setup = build(&agent(json!({"brain_access": own})), &ctx, &grants).await;
        assert_eq!(setup.system_prompt.contains("You have read access"), offered);
        assert_eq!(servers(&setup.issue(&grants, &audience(Binding::Bearer)).await).len(), usize::from(offered));
    }
}

#[tokio::test]
async fn a_step_of_gbrain_may_choose_the_brain() {
    for (chosen, of_grant, offered) in [(None, "t", 1), (Some("t2"), "t2", 1), (Some(""), "", 1), (Some("off"), "", 0)]
    {
        let grants = Granting::default();
        let ctx = SetupContext {
            brain_access: BrainAccess::Read,
            team_id: Some("t".into()),
            brain_team: chosen.map(str::to_owned),
            ..SetupContext::default()
        };
        let mut audience = audience(Binding::Bearer);
        audience.scope.team_id = Some("t".into());
        let setup = build(&agent(json!({"brain_access": "read"})), &ctx, &grants).await;
        assert_eq!(servers(&setup.issue(&grants, &audience).await).len(), offered);
        let minted = grants.minted.lock().unwrap();
        assert!(minted.iter().all(|(scope, _)| scope.team_id.as_deref() == Some(of_grant)), "{minted:?}");
    }
}

#[tokio::test]
async fn prompt_and_workspace() {
    let agent = agent(json!({
        "agent_input": {"system_prompt": "You code.", "compression_level": "lite", "llm_provider": "openai"},
        "addons": [{"type": "s3", "bucket": "b", "path": "ws/{workflow_id}/{project_id}"}],
    }));
    let ctx = SetupContext { workspace_run_id: "run1".into(), project_id: "p".into(), ..SetupContext::default() };
    let policy = OutputPolicy {
        mapping: vec![("pr".into(), "pr".into()), ("note".into(), "n".into())],
        ..OutputPolicy::default()
    };
    let registry = registry();
    let grants = Granting::default();
    let from = Sources { registry: &registry, secrets: &SECRETS, grants: &grants, github: &GitHub, memory: &Memory };
    let setup = AgentSetup::build(&agent, &ctx, &policy, from).await.unwrap();
    assert!(setup.system_prompt.starts_with("Be concise."));
    assert!(setup.system_prompt.contains("You code.\n\n## Output Protocol"));
    assert!(setup.system_prompt.contains("MUST include these fields:\n\n- pr\n- note"));
    assert!(setup.system_prompt.contains("Also include `step_status`"));
    assert_eq!(setup.extra["s3_path"], "ws/run1/p");
    assert_eq!(setup.extra["llm_api_key_env"], "OPENAI_API_KEY");
}

#[tokio::test]
async fn a_grant_goes_to_carriers_proxy_and_never_to_the_provider() {
    let llm = |issued: &Issued| (issued.config["extra"]["llm_base_url"].clone(), issued.config["model"].clone());
    let setup = |fields: Value, broker| async move {
        let grants = Granting { broker, ..Granting::default() };
        (build(&agent(json!({ "agent_input": fields })), &SetupContext::default(), &grants).await, grants)
    };
    let (own, proxied) = (audience(Binding::Bearer), json!("http://carrier/llm-proxy/anthropic"));

    let (chosen, grants) = setup(json!({"llm_provider": "Anthropic"}), true).await;
    assert_eq!(llm(&chosen.issue(&grants, &own).await), (proxied.clone(), json!("m")));
    let machine = audience(Binding::Runner { runner_id: "r1".into(), thumbprint: None });
    assert_eq!(llm(&chosen.issue(&grants, &machine).await), (proxied.clone(), Value::Null));

    let (with_model, grants) = setup(json!({"llm_provider": "anthropic", "model": "own"}), true).await;
    assert_eq!(llm(&with_model.issue(&grants, &own).await), (proxied, json!("own")));

    // Carrier has no key for this one, so the agent gets no grant for it.
    let (without_key, grants) = setup(json!({"llm_provider": "openai"}), true).await;
    assert_eq!(llm(&without_key.issue(&grants, &own).await), (json!("https://api.openai.com"), Value::Null));

    let (direct, grants) = setup(json!({"llm_provider": "anthropic"}), false).await;
    assert_eq!(llm(&direct.issue(&grants, &own).await), (json!("https://api.anthropic.com"), Value::Null));
}

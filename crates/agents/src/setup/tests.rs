use carrier_core::integrations::{LlmIntegration, McpIntegration};
use carrier_core::json;

use super::*;
use crate::ports::{Binding, GrantScope};
use crate::testing::{agent_with, GitHub, Granting, Memory, NoGit, Secrets};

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
    let from =
        Sources { registry: &registry, secrets: &SECRETS, grants, github: &GitHub, git: &GitHub, memory: &Memory };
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
    let from = Sources {
        registry: &registry,
        secrets: &SECRETS,
        grants: &grants,
        github: &GitHub,
        git: &GitHub,
        memory: &Memory,
    };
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

/// The setup of an agent that can work on repositories, or why there is none.
async fn build_git(fields: Value, ctx: &SetupContext, grants: &Granting, git: &dyn GitServers) -> Result<AgentSetup> {
    build_git_with(&registry(), fields, ctx, grants, git).await
}

async fn build_git_with(
    registry: &Registry,
    fields: Value,
    ctx: &SetupContext,
    grants: &Granting,
    git: &dyn GitServers,
) -> Result<AgentSetup> {
    let from = Sources { registry, secrets: &SECRETS, grants, github: &GitHub, git, memory: &Memory };
    AgentSetup::build(&agent(fields), ctx, &OutputPolicy::default(), from).await
}

fn brokered() -> Granting {
    Granting { broker: true, ..Granting::default() }
}

#[tokio::test]
async fn a_capability_is_resolved_to_the_server_of_the_integration() {
    for level in ["read", "write"] {
        // An add-on for the same server adds nothing to it.
        let fields = json!({"capabilities": {"git": level}, "addons": [{"type": "mcp", "servers": {"github": true}}]});
        let of_step = json!({"github": {"tools": ["get_*"]}});
        let ctx = SetupContext {
            github_repositories: vec!["acme/api".into()],
            mcp_access: vec![access::parse_access(&of_step).unwrap()],
            ..SetupContext::default()
        };
        let grants = brokered();
        let setup = build_git(fields, &ctx, &grants, &GitHub).await.unwrap();
        let issued = setup.issue(&grants, &audience(Binding::Bearer)).await;
        assert_eq!(servers(&issued), ["github"]);
        setup.check_issued(&issued).unwrap();
        let access = json!(setup.broker);
        assert_eq!(access["mcp_layers"]["github"], json!([[format!("{level}_*")], ["get_*"]]));
        assert_eq!(access["mcp_opts"]["github"]["permissions"], json!({"contents": level}));
        assert_eq!(access["mcp_opts"]["github"]["repositories"], json!(["acme/api"]));
    }
}

#[tokio::test]
async fn without_its_git_server_an_agent_does_not_start() {
    let fields = || json!({"capabilities": {"git": "read"}});
    let refused = |built: Result<AgentSetup>, why: &str| {
        let error = built.err().unwrap().to_string();
        assert!(
            error.contains("agent 'a' works on git repositories and cannot start") && error.contains(why),
            "{error}"
        );
    };
    let (none, denied) = (SetupContext::default(), access::parse_access(&json!({"github": null})).unwrap());
    refused(build_git(fields(), &none, &brokered(), &NoGit).await, "no git integration is configured");
    refused(build_git(fields(), &none, &Granting::default(), &GitHub).await, "MCP_BROKER_ENABLED=true");
    let denied = SetupContext { mcp_access: vec![denied], ..SetupContext::default() };
    refused(build_git(fields(), &denied, &brokered(), &GitHub).await, "denied for this use");
    let undeclared = Registry::default();
    let undeclared = build_git_with(&undeclared, fields(), &none, &brokered(), &GitHub).await;
    refused(undeclared, "not declared in MCP_INTEGRATIONS");
    // Through the broker too, but its credential reaches whatever it reaches.
    let server = json!([{"name": "github", "url": "http://gh/mcp", "api_key_env": "GH_TOKEN", "broker": "proxy"}]);
    let other_sign_in = Registry { mcp: serde_json::from_value(server).unwrap(), ..registry() };
    let other_sign_in = build_git_with(&other_sign_in, fields(), &none, &brokered(), &GitHub).await;
    refused(other_sign_in, "`auth: github_app`");

    // The grant is minted once it is known who gets the work.
    let setup = build_git(fields(), &none, &brokered(), &GitHub).await.unwrap();
    let broken = Granting { refuse: true, ..brokered() };
    let issued = setup.issue(&broken, &audience(Binding::Bearer)).await;
    assert!(setup.check_issued(&issued).unwrap_err().to_string().contains("MCP server 'github'"));
}

#[tokio::test]
async fn people_add_to_the_prompt_of_a_built_in_agent() {
    let input = json!({"system_prompt": "You code.", "additional_instructions": "Write German."});
    let prompt = |builtin: bool| {
        let agent = agent(json!({"builtin": builtin, "agent_input": input}));
        async move { build(&agent, &SetupContext::default(), &Granting::default()).await.system_prompt }
    };
    let told = prompt(true).await;
    assert!(told.starts_with("You code.\n\nAdditional instructions") && told.contains(":\n\nWrite German."), "{told}");
    // Other agents may use the key for something else.
    assert!(!prompt(false).await.contains("German"));
}

/// A person who chats with an agent has it work as in a workflow.
#[tokio::test]
async fn in_a_conversation_an_agent_keeps_its_git_tools() {
    let ctx = SetupContext { is_conversation: true, ..SetupContext::default() };
    let grants = brokered();
    let setup = build_git(json!({"capabilities": {"git": "write"}}), &ctx, &grants, &GitHub).await.unwrap();
    let issued = setup.issue(&grants, &audience(Binding::Bearer)).await;
    assert_eq!(servers(&issued), ["github"]);
    assert_eq!(json!(setup.broker)["mcp_layers"]["github"], json!([["write_*"]]));
}

fn only_reading(repositories: &[&str]) -> SetupContext {
    SetupContext {
        github_read_only: true,
        github_repositories: repositories.iter().map(|name| (*name).to_owned()).collect(),
        github_fallback_app: Some("workflows".into()),
        ..SetupContext::default()
    }
}

/// Whatever the tool, the agent and the step ask for, and whoever holds the token.
#[tokio::test]
async fn no_token_that_can_write_is_handed_to_an_agent_that_only_reads() {
    let mut registry = registry();
    registry.tools = serde_json::from_value(json!({"gh": {"command": "gh", "env": {
        "ALL": {"github_app": true},
        "SOME": {"github_app": true, "permissions": {"contents": "write", "workflows": "write"}},
        "GH_TOKEN": {"from_config": "HUB_TOKEN"},
        "MINE": {"from_config": "JIRA_KEY"},
        "FIXED": {"value": "token"},
    }}, "jira": {"command": "jira", "env": {
        "KEY": {"from_config": "JIRA_KEY"}, "CODE": {"from_config": "GH_TOKEN"}, "GITLAB_TOKEN": {"value": "token"},
    }}}))
    .unwrap();
    registry.forwarded_keys = vec!["GH_TOKEN".into(), "HUB_TOKEN".into()];
    let fields = json!({"addons": [{"type": "tools", "tools": {"gh": true, "jira": true}}]});
    let env_vars = json!([
        {"name": "GITHUB_PAT", "from_config": "HUB_TOKEN"}, {"name": "OTHER", "from_config": "GH_TOKEN"},
        {"name": "X", "value": 1},
    ]);
    let grants = Granting::default();
    for (repositories, scope) in [(&[][..], "null"), (&["o/r"][..], "[\"o/r\"]")] {
        let ctx =
            SetupContext { env_vars: serde_json::from_value(env_vars.clone()).unwrap(), ..only_reading(repositories) };
        let setup = build_git_with(&registry, fields.clone(), &ctx, &grants, &GitHub).await.unwrap();
        assert!(setup.system_prompt.contains("Git hosts are read-only"));
        assert_eq!(json!(setup.env_vars), json!({"X": "1"}));
        let issued = setup.issue(&grants, &audience(Binding::Bearer)).await;
        let env = issued.config["tools"][0]["env"].as_object().unwrap();
        assert_eq!(env.keys().collect::<Vec<_>>(), ["ALL", "SOME"]);
        assert_eq!(issued.config["tools"][1]["env"], json!({"KEY": "jira-token"}));
        let all = env["ALL"].as_str().unwrap();
        assert!(all.contains(scope) && all.contains("\"contents\":\"read\"") && !all.contains("write"), "{all}");
        assert!(env["SOME"].as_str().unwrap().ends_with("{\"contents\":\"read\"}"), "{env:?}");
        assert_eq!(issued.config["credentials"].get("GH_TOKEN"), None);
    }
}

#[tokio::test]
async fn the_grant_of_an_agent_that_only_reads_cannot_write() {
    let mut registry = registry();
    let more = json!([
        {"name": "hub", "url": "http://hub/mcp", "api_key_env": "GH_TOKEN", "broker": "proxy"},
        {"name": "local", "transport": "stdio", "command": "x", "auth": "github_app"},
    ]);
    registry.mcp.extend(serde_json::from_value::<Vec<McpIntegration>>(more).unwrap());
    let servers_on = json!({"github": {"permissions": {"issues": "write"}}, "hub": true, "local": true, "wiki": true});
    let by_addon = json!({"addons": [{"type": "mcp", "servers": servers_on}]});
    let open = json!({"addons": [{"type": "mcp", "servers": {"github": true, "wiki": true}}]});
    let by_capability =
        json!({"capabilities": {"git": "write"}, "addons": [{"type": "mcp", "servers": {"wiki": true}}]});
    for (fields, permission) in [(by_addon, "issues"), (open, "contents"), (by_capability, "contents")] {
        let grants = brokered();
        let setup = build_git_with(&registry, fields, &only_reading(&[]), &grants, &GitHub).await.unwrap();
        let issued = setup.issue(&grants, &audience(Binding::Bearer)).await;
        let mut names = servers(&issued);
        names.sort_unstable();
        assert_eq!(names, ["github", "wiki"]);
        assert!(!Value::Object(issued.config.clone()).to_string().contains("git_credentials"));
        let options = grants.minted.lock().unwrap()[0].1["mcp_opts"]["github"].clone();
        let levels = options["permissions"].as_object().unwrap();
        assert!(levels.contains_key(permission) && levels.values().all(|level| level == "read"), "{options}");
        assert_eq!(options.get("fallback_app"), None);
    }

    // Repositories of its own make no difference.
    let grants = brokered();
    let fields = json!({"capabilities": {"git": "write"}});
    build_git(fields.clone(), &only_reading(&["o/r"]), &grants, &GitHub)
        .await
        .unwrap()
        .issue(&grants, &audience(Binding::Bearer))
        .await;
    let options = grants.minted.lock().unwrap()[0].1["mcp_opts"]["github"].clone();
    assert_eq!((&options["permissions"], options.get("fallback_app")), (&json!({"contents": "read"}), None));

    // What cannot be limited is no git server for it.
    registry.mcp = serde_json::from_value(json!([
        {"name": "github", "transport": "stdio", "command": "x", "auth": "github_app"},
    ]))
    .unwrap();
    let refused = build_git_with(&registry, fields, &only_reading(&[]), &brokered(), &GitHub).await.err().unwrap();
    assert!(refused.to_string().contains("cannot be limited to reading"), "{refused}");
}

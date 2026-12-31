use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::secrets::{FetchSecret, Secrets};

fn try_settings(vars: &[(&str, &str)]) -> Result<Settings> {
    Settings::from_vars(vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())))
}

fn settings(vars: &[(&str, &str)]) -> Settings {
    try_settings(vars).unwrap()
}

#[test]
fn defaults() {
    let s = settings(&[]);
    assert_eq!(s.app.base_url, "http://localhost:8000");
    assert_eq!(s.app.allowed_origins, ["http://localhost:3000"]);
    assert_eq!(s.mongodb.uri.expose(), "mongodb://localhost:27017");
    assert_eq!(s.mongodb.backend, WorkflowBackend::LocalFiles);
    assert_eq!(s.mongodb.database, "langgraph_backend");
    assert_eq!(s.run_ownership.lease_ttl, Duration::from_secs(60));
    assert_eq!(s.oauth.algorithms, ["RS256"]);
    assert!(!s.oauth.enabled && !s.authorization.enforce);
    assert!(s.authorization.deny_roles.contains(&"ORG_USER_MANAGER".to_owned()));
    assert_eq!(s.llm.meta_provider.as_deref(), Some("openrouter"));
    assert_eq!(s.google.scopes.len(), 3);
    assert_eq!(s.streams.chunk_bytes, 524_288);
    assert_eq!(s.datasource_grant_key(), None);
    assert_eq!(s.quota.queue_tick, Duration::from_secs(30));
    assert_eq!(s.runners.proxy_release_check_interval, Duration::from_secs(3600));
    assert_eq!(s.runners.proxy_release_channel, ProxyChannel::Stable);
    assert_eq!(s.github.wait_checks_interval, Duration::from_secs(900));
    assert!(s.warnings.is_empty());
}

#[test]
fn how_often_background_jobs_run_is_configurable() {
    let s = settings(&[("QUOTA_QUEUE_TICK_SECONDS", "1"), ("GITHUB_WAIT_CHECKS_SWEEP_INTERVAL_S", "0")]);
    assert_eq!(s.quota.queue_tick, Duration::from_secs(1));
    assert!(s.github.wait_checks_interval.is_zero(), "off");
    let error = try_settings(&[("PROXY_RELEASE_CHECK_INTERVAL_S", "59")]).unwrap_err().to_string();
    assert!(error.contains("PROXY_RELEASE_CHECK_INTERVAL_S: 59 is out of range"), "{error}");
}

#[test]
fn reports_every_problem_at_once() {
    let error = try_settings(&[
        ("OAUTH_ENABLED", "maybe"),
        ("RUN_LEASE_TTL_S", "0"),
        ("WORKFLOW_BACKEND", "postgres"),
        ("LLM_INTEGRATIONS", r#"[{"name": "x"}]"#),
        ("AUTH_LOGIN_SCRIPT", "x"),
        ("AUTH_LOGIN_SCRIPT_PATH", "y"),
        ("SECRET_HOST_BINDINGS", r#"{"A": [1]}"#),
        ("INTEGRATION_SECRET_LOCAL_KEY", "too-short"),
    ])
    .unwrap_err()
    .to_string();
    for part in [
        "OAUTH_ENABLED: 'maybe'",
        "RUN_LEASE_TTL_S: 0 is out of range",
        "WORKFLOW_BACKEND: 'postgres' is not one of",
        "LLM_INTEGRATIONS: must be a JSON array of integration objects: missing field `base_url`",
        "Set AUTH_LOGIN_SCRIPT or AUTH_LOGIN_SCRIPT_PATH, not both",
        "SECRET_HOST_BINDINGS: hosts of 'A'",
        "INTEGRATION_SECRET_LOCAL_KEY must be 32 random bytes",
    ] {
        assert!(error.contains(part), "{part} not in {error}");
    }
    assert!(!error.contains("too-short"), "{error}");
}

#[test]
fn debug_never_prints_a_secret() {
    let s = settings(&[
        ("MONGODB_URI", "mongodb://u:hunter2-secret@h/db"),
        ("SLACK_BOT_TOKEN", "xoxb-hunter2-secret"),
        ("GBRAIN_TEAMS", r#"{"t": {"url": "https://b", "api_key": "hunter2-secret"}}"#),
        ("MCP_INTEGRATIONS", r#"[{"name": "m", "api_key": "hunter2-secret", "env": {"T": "hunter2-secret"}}]"#),
        ("AGENT_TOOLS", r#"{"t": {"env": {"A": {"value": "hunter2-secret"}}}}"#),
        ("SERVICE_AUTH_PRIVATE_KEY", "hunter2-secret"),
    ]);
    assert!(!format!("{s:?}").contains("hunter2"));
}

#[test]
fn grant_keys_fall_back() {
    let key = |vars: &[(&str, &str)]| {
        let s = settings(vars);
        [s.datasource_grant_key(), s.callback_grant_key(), s.brain_grant_key()]
            .map(|k| k.map(|k| k.expose().to_owned()).unwrap_or_default())
    };
    assert_eq!(key(&[("MCP_DATASOURCES_API_KEY", "api\n")]), ["api", "api", "api"]);
    assert_eq!(
        key(&[
            ("MCP_DATASOURCES_API_KEY", "api"),
            ("DATASOURCE_GRANT_SIGNING_KEY", "ds"),
            ("CALLBACK_GRANT_SIGNING_KEY", "cb"),
            ("BRAIN_GRANT_SIGNING_KEY", "  "),
        ]),
        ["ds", "cb", "ds"]
    );
}

#[test]
fn builds_the_database_uri_for_google_identity() {
    let uri = |uri: &str| {
        settings(&[("MONGODB_URI", uri), ("MONGODB_AUTH", "gcp-oidc"), ("MONGODB_OIDC_AUDIENCE", "aud-1")])
            .mongodb_uri()
            .unwrap()
            .expose()
            .to_owned()
    };
    let options = "authMechanism=MONGODB-OIDC&authMechanismProperties=ENVIRONMENT:gcp,TOKEN_RESOURCE:aud-1";
    for (given, prefix) in [
        ("mongodb+srv://c.example.net/db", "mongodb+srv://c.example.net/db?"),
        ("mongodb+srv://c.example.net", "mongodb+srv://c.example.net/?"),
        ("mongodb+srv://c.example.net/?retryWrites=true", "mongodb+srv://c.example.net/?retryWrites=true&"),
    ] {
        assert_eq!(uri(given), format!("{prefix}{options}"));
    }
    let with_password = [("MONGODB_URI", "mongodb://u:pw@h/db"), ("MONGODB_AUTH", "gcp-oidc")];
    assert!(try_settings(&with_password).unwrap_err().to_string().contains("MONGODB_OIDC_AUDIENCE"));
    let refused = try_settings(&[with_password[0], with_password[1], ("MONGODB_OIDC_AUDIENCE", "a")]);
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("must not carry a password") && !refused.contains("pw@"), "{refused}");
}

#[test]
fn service_identities_combine_flat_and_declared() {
    let flat = [("SERVICE_AUTH_TOKEN_URL", "https://t"), ("SERVICE_AUTH_CLIENT_ID", "c")];
    let names = |vars: &[(&str, &str)]| {
        settings(vars)
            .service_auth
            .identities()
            .iter()
            .map(|i| format!("{}={}", i.name, i.client_id))
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&flat), ["default=c"]);
    let entry = r#"[{"name": "crm", "token_url": "t", "client_id": "x", "audience": "a"}]"#;
    assert_eq!(names(&[flat[0], flat[1], ("SERVICE_AUTH_IDENTITIES", entry)]), ["default=c", "crm=x"]);
    let replacing = r#"[{"token_url": "t", "client_id": "new", "audience": "a"}]"#;
    assert_eq!(names(&[flat[0], flat[1], ("SERVICE_AUTH_IDENTITIES", replacing)]), ["default=new"]);
    assert!(names(&[]).is_empty());
}

#[test]
fn scripts_may_have_a_namespace_of_their_own() {
    let s = settings(&[("AGENT_NAMESPACE", "agents"), ("SCRIPT_SANDBOX_NAMESPACE", "scripts")]);
    assert_eq!((s.agents.namespace.as_str(), s.script_sandbox.namespace.as_deref()), ("agents", Some("scripts")));
    assert_eq!(settings(&[]).script_sandbox.namespace, None);
}

#[test]
fn builds_the_mcp_registry() {
    let s = settings(&[
        ("PORT", "9000"),
        ("AGENT_CALLBACK_URL", "http://carrier.ns.svc:8000/"),
        ("BASE_URL", "https://carrier.example"),
        (
            "MCP_INTEGRATIONS",
            r#"[{"name": "github", "url": "https://mcp", "auth": "github_app"},
            {"name": "docs", "url": "https://docs", "auth": "none"}]"#,
        ),
        ("MCP_JIRA_ENABLED", "true"),
        ("MCP_BROKER_ENABLED", "true"),
    ]);
    let all = s.mcp_integrations();
    assert_eq!(all.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["datasources", "github", "docs"]);
    assert_eq!(all[0].url.as_deref(), Some("http://127.0.0.1:9000/mcp/datasources"));
    assert_eq!(all[0].url_for_agents(), Some("http://carrier.ns.svc:8000/mcp/datasources"));
    assert_eq!(all.iter().map(McpIntegration::brokered).collect::<Vec<_>>(), [false, true, false]);
    assert_eq!(s.warnings, ["MCP_JIRA_ENABLED has no effect: declare the server 'jira' in MCP_INTEGRATIONS"]);
    assert_eq!(
        s.agent_mcp_allowed_hosts(),
        ["carrier.ns.svc:8000", "carrier.ns.svc", "carrier.ns.svc:*", "carrier.example", "carrier.example:*"]
    );
}

#[test]
fn drops_unsafe_write_prefixes() {
    let s = settings(&[("GBRAIN_WRITE_PREFIXES_ALLOWED", "kb/initiatives, /a/b/, kb/, a/../b, a\\b/c, a/b")]);
    assert_eq!(s.brain.write_prefixes_allowed, ["kb/initiatives/", "a/b/"]);
    assert_eq!(s.warnings.len(), 3);
}

#[test]
fn takeover_defaults_to_cloud_run_with_mongodb() {
    let cloud_run = ("K_SERVICE", "carrier-prod");
    let mongo = ("WORKFLOW_BACKEND", "mongodb");
    assert!(settings(&[cloud_run, mongo]).instance_takeover_active());
    assert!(!settings(&[cloud_run]).instance_takeover_active());
    assert!(!settings(&[cloud_run, mongo, ("INSTANCE_TAKEOVER_ENABLED", "false")]).instance_takeover_active());
    assert_eq!(settings(&[cloud_run]).instance_takeover.document_key(), "carrier-prod");
    assert_eq!(settings(&[]).instance_takeover.document_key(), "carrier");
}

struct NoSecrets;

#[async_trait::async_trait]
impl FetchSecret for NoSecrets {
    async fn fetch(&self, _: &str) -> Result<String> {
        Err(Error::Unavailable("unused".into()))
    }
}

#[tokio::test]
async fn documents_resolve_their_secrets_by_name() {
    let vars: BTreeMap<_, _> = [
        ("GH_MCP", "g-key"),
        ("JIRA_API_TOKEN", "j"),
        (
            "MCP_INTEGRATIONS",
            r#"[{"name": "github", "url": "https://m", "api_key_env": "GH_MCP"},
            {"name": "bare", "url": "https://m"},
            {"name": "local", "transport": "stdio", "command": "x", "env": {"A": "1"},
             "env_from_config": {"B": "JIRA_API_TOKEN", "C": "MISSING"}}]"#,
        ),
        (
            "AGENT_TOOLS",
            r#"{"jira": {"env": {"T": {"from_config": "JIRA_API_TOKEN"}, "U": {"value": "u"},
            "G": {"github_app": true}, "N": {"from_config": "MISSING"}}}}"#,
        ),
        (
            "LLM_INTEGRATIONS",
            r#"[{"name": "open-router", "base_url": "https://o", "default_model": "m"},
            {"name": "a", "base_url": "https://api.anthropic.com/v1", "default_model": "m", "api_key_env": "K"}]"#,
        ),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .into();
    let secrets = Secrets::new(vars, Arc::new(NoSecrets)).unwrap();
    let s = secrets.settings().await.unwrap();

    let [_, github, bare, local] = &s.mcp_integrations()[..] else { panic!("four servers") };
    assert_eq!(github.resolve_api_key(&secrets).await.unwrap().as_deref(), Some("g-key"));
    assert!(github.is_configured(&secrets).await && !bare.is_configured(&secrets).await);
    let env = local.resolve_env(&secrets).await.unwrap();
    assert_eq!(env, [("A", "1"), ("B", "j")].map(|(k, v)| (k.to_owned(), v.to_owned())).into());

    let env = s.agents.tools["jira"].resolve_env(&secrets).await.unwrap();
    assert_eq!(env, [("T", "j"), ("U", "u")].map(|(k, v)| (k.to_owned(), v.to_owned())).into());
    assert_eq!(s.tool_env_names(), ["G", "JIRA_API_TOKEN", "MISSING", "N", "T", "U"]);

    let openrouter = s.llm.integration("Open-Router").unwrap();
    assert_eq!(openrouter.api_key_name(), "OPEN_ROUTER_API_KEY");
    assert_eq!(openrouter.api_style(), ApiStyle::OpenAi);
    let anthropic = s.llm.integration("a").unwrap();
    assert_eq!((anthropic.api_key_name().as_str(), anthropic.api_style()), ("K", ApiStyle::Anthropic));
}

#[test]
fn team_brains_take_every_documented_key() {
    let teams = r#"{
        "t1": {"url": "https://b1", "api_key": "k\n", "tool_prefix": "x_", "write_namespace": "kb", "timeout_seconds": 5,
               "wake_secret": "w"},
        "Team Two": {"url": "https://b2", "auth": {"type": "client_credentials", "token_url": "https://t",
                     "client_id": "c", "client_secret": "s", "scope": "read write",
                     "auth_method": "client_secret_post"}},
        "t3": {"url": "https://b3", "auth": {}}}"#;
    let s = settings(&[("GBRAIN_TEAMS", teams)]);
    let secret = |text: &str| Some(Secret::new(text));
    let one = &s.brain.teams["t1"];
    assert_eq!((&one.api_key, &one.wake_secret), (&secret("k"), &secret("w")));
    assert_eq!((one.tool_prefix.as_deref(), one.write_namespace.as_deref()), (Some("x_"), Some("kb")));
    assert_eq!((one.timeout_seconds, one.auth.kind), (Some(5.0), BrainAuthType::ApiKey));
    let expected = BrainTeamAuth {
        kind: BrainAuthType::ClientCredentials,
        token_url: "https://t".into(),
        client_id: "c".into(),
        client_secret: secret("s"),
        scope: "read write".into(),
        auth_method: BrainTokenMethod::ClientSecretPost,
    };
    assert_eq!(s.brain.teams["Team Two"].auth, expected);
    assert_eq!(s.brain.teams["t3"].auth, BrainTeamAuth::default());
}

#[test]
fn an_unusable_team_brain_does_not_stop_the_deployment() {
    let teams = r#"{
        "good": {"url": "https://b", "api_key": null, "auth": null},
        "no-url": {"api_key": "hunter2-secret"},
        "basic": {"url": "https://b", "auth": {"type": "basic", "client_secret": "hunter2-secret"}},
        "text": "hunter2-secret",
        "timeout": {"url": "https://b", "timeout_seconds": "hunter2-secret"}}"#;
    let s = settings(&[("GBRAIN_TEAMS", teams)]);
    assert_eq!(s.brain.teams.keys().collect::<Vec<_>>(), ["good"]);
    assert_eq!((&s.brain.teams["good"].api_key, s.brain.teams["good"].auth.kind), (&None, BrainAuthType::ApiKey));
    let warnings = s.warnings.join("\n");
    assert_eq!(s.warnings.len(), 4, "{warnings}");
    for expected in
        ["'no-url' is unusable and ignored: missing field `url`", "'basic' is", "client_credentials", "'text'"]
    {
        assert!(warnings.contains(expected), "{expected}: {warnings}");
    }
    assert!(warnings.lines().all(|line| line.starts_with("GBRAIN_TEAMS: ")) && !warnings.contains("hunter2"));

    // What is no object at all is a mistake about the whole variable.
    for broken in ["[]", "{"] {
        let error = try_settings(&[("GBRAIN_TEAMS", broken)]).unwrap_err().to_string();
        assert!(error.contains("GBRAIN_TEAMS: must be a JSON object"), "{error}");
    }
}

#[test]
fn variables_without_effect_are_named() {
    let set = [
        ("DEBUG", "true"),
        ("run_ownership_enabled", "false"),
        ("RUN_ACQUIRE_WAIT_S", " "),
        ("LANGCHAIN_TRACING_V2", "true"),
        ("GOOGLE_APPLICATION_CREDENTIALS_JSON", "{\"private_key\": \"unit-test-key\"}"),
    ];
    let warnings = settings(&set).warnings;
    assert_eq!(warnings.len(), 4, "{warnings:?}");
    for name in ["DEBUG has no effect: RUST_LOG", "run_ownership_enabled has", "LANGCHAIN_TRACING_V2 has"] {
        assert!(warnings.iter().any(|w| w.starts_with(name)), "{name}: {warnings:?}");
    }
    assert!(!warnings.concat().contains("unit-test-key"));
}

#[test]
fn templates_see_listed_variables_but_no_secrets() {
    let vars = [
        ("TEMPLATE_ENV_ALLOWLIST", "REGION, GITHUB_TOKEN,_HIDDEN,ABSENT,ADDRESS, "),
        ("REGION", "eu"),
        ("GITHUB_TOKEN", "x"),
        ("_HIDDEN", "x"),
        ("ADDRESS", "https://unit-test-secret-value@host.test"),
        ("UNLISTED", "x"),
    ];
    carrier_net::mask::masker().add("unit-test-secret-value");
    let owned = vars.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect();
    let env = settings(&vars).template_env(&owned);
    assert_eq!(env.allowed.into_iter().collect::<Vec<_>>(), [("REGION".to_owned(), "eu".to_owned())]);
    assert_eq!(env.refused, ["GITHUB_TOKEN", "ADDRESS"]);
    assert_eq!(
        settings(&vars[1..]).template_env(&vars[1..].iter().map(|(n, v)| ((*n).into(), (*v).into())).collect()),
        TemplateEnv::default()
    );
}

#[test]
fn extra_github_apps_are_read_by_name_and_never_stop_the_server() {
    let s = settings(&[
        ("GITHUB_EXTRA_APPS", "ci-files, half, Bad_Name, ci-files, installation"),
        ("GITHUB_EXTRA_APP_CI_FILES_ID", "7"),
        ("GITHUB_EXTRA_APP_CI_FILES_PRIVATE_KEY", "hunter2-pem"),
        ("GITHUB_EXTRA_APP_HALF_ID", "8"),
        // The main App's: no name reaches it.
        ("GITHUB_APP_INSTALLATION_ID", "42"),
    ]);
    let apps: Vec<_> = s.github.extra_apps.iter().map(|app| (app.name.as_str(), app.app_id.as_deref())).collect();
    assert_eq!(apps, [("ci-files", Some("7")), ("half", Some("8")), ("installation", None)]);
    assert_eq!(s.github.extra_apps[0].private_key.as_ref().unwrap().expose(), "hunter2-pem");
    let warnings = s.warnings.join("\n");
    for part in ["'Bad_Name'", "'ci-files'", "GITHUB_EXTRA_APP_HALF_PRIVATE_KEY", "GITHUB_EXTRA_APP_INSTALLATION_ID"] {
        assert!(warnings.contains(part), "{part}: {warnings}");
    }
    assert!(!format!("{s:?}").contains("hunter2"));
}

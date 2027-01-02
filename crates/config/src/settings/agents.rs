use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;

use super::documents::AgentTool;
use super::McpIntegration;
use crate::reader::settings;
use crate::Secret;

settings! {
    /// Starting agents and hearing back from them.
    Agents {
        /// Bash-level tools an agent's `tools` addon can enable.
        tools: BTreeMap<String, AgentTool> = json("AGENT_TOOLS", "a JSON object of {tool name: spec}"),
        /// Credentials every agent step gets besides the LLM keys, and the
        /// only ones a step's `env_vars` may refer to.
        forwarded_config_keys: Vec<String> = list("AGENT_FORWARDED_CONFIG_KEYS", &[]),
        poll_interval: Duration = seconds("AGENT_POLL_INTERVAL_SECONDS", 10.0, 0.0),
        max_loops: u32 = number("AGENT_MAX_LOOPS", 3, 0..=u32::MAX),
        /// Kubernetes namespace agents are deployed to.
        namespace: String = text("AGENT_NAMESPACE", "langgraph"),
        /// Address agents call back on, when `BASE_URL` is not reachable for them.
        callback_url: Option<String> = optional("AGENT_CALLBACK_URL"),
        service_account: Option<String> = optional("AGENT_SERVICE_ACCOUNT"),
        /// Helm charts (globs) an agent may use. Empty: none.
        helm_chart_allowlist: Vec<String> = list("AGENT_HELM_CHART_ALLOWLIST", &[]),
        /// OCI registries (globs) carrier may log in to with its own identity.
        helm_registry_login_allowlist: Vec<String> = list("AGENT_HELM_REGISTRY_LOGIN_ALLOWLIST", &[]),
        docker_registry_username: Option<String> = optional("DOCKER_REGISTRY_USERNAME"),
        docker_registry_password: Option<Secret> = secret("DOCKER_REGISTRY_PASSWORD"),
        /// Checkout of pi-cloud-agent; `None` = no local runtime.
        local_dir: Option<String> = optional("LOCAL_AGENT_DIR"),
        local_command: String = text("LOCAL_AGENT_COMMAND", "node src/server.js"),
        /// A concurrency slot without a heartbeat for this long is freed.
        concurrency_ttl: Duration = seconds("AGENT_CONCURRENCY_TTL_S", 120.0, 1.0),
        /// How often the next step in the queue of a runtime asks for a slot.
        concurrency_poll: Duration = seconds("AGENT_CONCURRENCY_POLL_S", 2.0, 0.0),
    }
}

settings! {
    /// The chat of the product. Off: none of its routes does anything.
    Chat {
        enabled: bool = flag("CHAT_ENABLED", false),
    }
}

settings! {
    /// Development chats with agents on connected machines.
    ChatSessions {
        /// A session is as good as a shell on the machine.
        enabled: bool = flag("CHAT_SESSIONS_ENABLED", false),
    }
}

settings! {
    /// Grants handed to agents and the proof of identity they need.
    AgentGrants {
        /// Agents get a run-bound grant instead of MCP tokens and LLM keys.
        broker_enabled: bool = flag("MCP_BROKER_ENABLED", false),
        /// EC P-256 KMS key version that signs grants; preferred.
        kms_key_version: Option<String> = optional("AGENT_GRANT_KMS_KEY_VERSION"),
        /// HMAC key, for deployments without KMS.
        signing_key: Option<Secret> = secret("AGENT_GRANT_SIGNING_KEY"),
        max_ttl: Duration = seconds("AGENT_GRANT_MAX_TTL_SECONDS", 43_200.0, 1.0),
        tools_cache: Duration = seconds("MCP_PROXY_TOOLS_CACHE_SECONDS", 300.0, 0.0),
        /// Falls back to the data source grant key.
        callback_signing_key: Option<Secret> = secret("CALLBACK_GRANT_SIGNING_KEY"),
        callback_ttl: Duration = seconds("CALLBACK_GRANT_TTL_SECONDS", 86_400.0, 1.0),
        /// Refuse agent callbacks without a grant.
        callback_required: bool = flag("AGENT_CALLBACK_GRANT_REQUIRED", false),
        /// Honour a grant only with proof of the agent it was issued to.
        identity_required: bool = flag("AGENT_IDENTITY_REQUIRED", false),
        identity_audience: String = text("AGENT_IDENTITY_AUDIENCE", "carrier"),
        /// Ask helm agents to present their ServiceAccount token.
        identity_pod_tokens: bool = flag("AGENT_IDENTITY_POD_TOKENS", false),
        /// Image digests agent pods may run. Empty: not checked.
        image_digest_allowlist: Vec<String> = list("AGENT_IMAGE_DIGEST_ALLOWLIST", &[]),
        /// Agents whose Claude Code sessions also load the MCP servers and
        /// settings of the machine they run on. `*`: all of them.
        machine_access: Vec<String> = list("AGENT_MACHINE_ACCESS", &[]),
        runner_proof_max_age: Duration = seconds("RUNNER_PROOF_MAX_AGE_SECONDS", 300.0, 0.0),
    }
}

/// Which builds of acp-web-proxy connected machines follow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyChannel {
    /// The latest release, `vX.Y.Z`.
    #[default]
    Stable,
    /// The newest pre-release `vX.Y.Z-staging.N`, a build of its `staging` branch.
    Staging,
}

settings! {
    /// Machines connected with acp-web-proxy, and runtime pools of them.
    Runners {
        enabled: bool = flag("ACP_RUNNERS_ENABLED", true),
        enrollment_ttl: Duration = seconds("ACP_RUNNER_ENROLLMENT_TTL_S", 600.0, 1.0),
        /// Roles that may approve a machine, on top of WRITE. Empty: anyone with WRITE.
        enroll_roles: Vec<String> = list("ACP_RUNNER_ENROLL_ROLES", &[]),
        /// How long a step waits for an offline runner.
        wait: Duration = seconds("ACP_RUNNER_WAIT_S", 600.0, 0.0),
        /// How long a run's pool member may be offline before the run moves on.
        pool_grace: Duration = seconds("ACP_POOL_GRACE_S", 120.0, 0.0),
        /// How long a step waits for any pool member. 0: until one comes online.
        pool_wait: Duration = seconds("ACP_POOL_WAIT_S", 0.0, 0.0),
        workspace_url_ttl: Duration = seconds("ACP_RUNNER_WORKSPACE_URL_TTL_S", 86_400.0, 1.0),
        /// GitHub repository of acp-web-proxy.
        proxy_repo: String = text("ACP_PROXY_REPO", "comtihon/acp-web-proxy"),
        /// Follow acp-web-proxy releases.
        proxy_auto_update: bool = flag("PROXY_AUTO_UPDATE_ENABLED", true),
        proxy_release_channel: ProxyChannel = choice("PROXY_RELEASE_CHANNEL", "stable, staging"),
        /// How often to look for one.
        proxy_release_check_interval: Duration = seconds("PROXY_RELEASE_CHECK_INTERVAL_S", 3600.0, 60.0),
        /// Age a release must have before it is taken.
        proxy_release_soak: Duration = seconds("PROXY_RELEASE_SOAK_S", 3600.0, 0.0),
        proxy_release_require_bot: bool = flag("PROXY_RELEASE_REQUIRE_BOT", true),
        proxy_release_bot_logins: Vec<String> = list("PROXY_RELEASE_BOT_LOGINS", &["github-actions[bot]"]),
    }
}

settings! {
    /// Waiting for a runtime whose usage limit or credits ran out.
    Quota {
        /// Time zone of a reset time given without one.
        default_time_zone: String = text("USAGE_LIMIT_DEFAULT_TZ", "UTC"),
        /// Added to the reset time.
        resume_margin: Duration = seconds("USAGE_LIMIT_RESUME_MARGIN_SECONDS", 120.0, 0.0),
        /// Next try when the runtime did not say when it resets.
        retry: Duration = seconds("QUOTA_RETRY_SECONDS", 3600.0, 1.0),
        /// How often the queue looks for locks that are due; the job runs at
        /// most every 5 s.
        queue_tick: Duration = seconds("QUOTA_QUEUE_TICK_SECONDS", 30.0, 0.0),
    }
}

settings! {
    /// MCP servers agents may be granted, and those carrier serves itself.
    Mcp {
        /// See [`super::Settings::mcp_integrations`] for the complete list.
        declared: Vec<McpIntegration> = json("MCP_INTEGRATIONS", "a JSON array of server objects"),
        datasources_enabled: bool = flag("MCP_DATASOURCES_ENABLED", true),
        datasources_url: Option<String> = optional("MCP_DATASOURCES_URL"),
        /// Unscoped key of carrier's own client.
        datasources_api_key: Option<Secret> = secret("MCP_DATASOURCES_API_KEY"),
        /// Accept that key from loopback only.
        datasources_api_key_loopback_only: bool = flag("MCP_DATASOURCES_API_KEY_LOOPBACK_ONLY", true),
        /// `Host` values the data source and brain endpoints accept besides
        /// loopback. `None`: derived from the addresses agents are given.
        datasources_allowed_hosts: Option<Vec<String>> = optional_list("MCP_DATASOURCES_ALLOWED_HOSTS"),
        /// Falls back to `MCP_DATASOURCES_API_KEY`.
        datasource_grant_signing_key: Option<Secret> = secret("DATASOURCE_GRANT_SIGNING_KEY"),
        datasource_grant_ttl: Duration = seconds("DATASOURCE_GRANT_TTL_SECONDS", 86_400.0, 1.0),
        management_enabled: bool = flag("MANAGEMENT_MCP_ENABLED", true),
        management_api_key: Option<Secret> = secret("MANAGEMENT_MCP_API_KEY"),
        /// `None`: loopback only.
        management_allowed_hosts: Option<Vec<String>> = optional_list("MANAGEMENT_MCP_ALLOWED_HOSTS"),
    }
}

settings! {
    /// Isolation of `python` steps.
    ScriptSandbox {
        image: String = text("SCRIPT_SANDBOX_IMAGE", "python:3.12-slim"),
        /// Kubernetes namespace of script pods; `None` = where agents run.
        namespace: Option<String> = optional("SCRIPT_SANDBOX_NAMESPACE"),
        timeout: Duration = seconds("SCRIPT_SANDBOX_TIMEOUT", 60.0, 0.001),
        memory_mb: u32 = number("SCRIPT_SANDBOX_MEMORY_MB", 512, 1..=u32::MAX),
        /// Ephemeral storage of a Kubernetes sandbox.
        workspace_limit_mb: u32 = number("SANDBOX_WORKSPACE_LIMIT_MB", 10_240, 1..=u32::MAX),
        data_limit_mb: u32 = number("SANDBOX_DATA_LIMIT_MB", 2048, 1..=u32::MAX),
    }
}

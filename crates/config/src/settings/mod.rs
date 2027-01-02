//! Everything a deployment configures, grouped by concern. Each field names
//! the variable it is read from where it is declared.

mod access;
mod agents;
mod data;
mod documents;
mod integrations;
mod server;
mod template_env;
mod unused;

use std::collections::BTreeMap;

use carrier_core::{Error, Result};
use carrier_net::local_key::LocalKey;
use url::Url;

pub use access::{Authorization, LoginScript, OAuth, SecretsBackend, SecretsConfig, ServiceAuth};
pub use agents::{AgentGrants, Agents, Chat, ChatSessions, Mcp, ProxyChannel, Quota, Runners, ScriptSandbox};
pub use carrier_core::integrations::{
    ApiStyle, LlmAuth, LlmIntegration, McpAuth, McpBroker, McpIntegration, McpTransport, McpUrlFrom,
};
pub use data::{
    Approvals, DataSources, MongoAuth, MongoDb, SecretStorage, SheetsCompute, StepOutputs, StreamBackend, Streams,
    WorkflowBackend,
};
pub use documents::{
    AgentTool, AgentToolCli, AgentToolEnv, AgentToolHook, BrainAuthType, BrainTeam, BrainTeamAuth, BrainTokenMethod,
    ServiceIdentity,
};
pub(crate) use integrations::GITHUB_EXTRA_APP;
pub use integrations::{
    normalize_write_prefix, Brain, DefinitionRepos, GitHub, GitHubExtraApp, GoogleWorkspace, Llm, OpenHands, PubSub,
    Sentry, Slack,
};
pub use server::{App, ErrorReporting, InstanceTakeover, RunOwnership, Schedules};
pub use template_env::TemplateEnv;

use crate::reader::Reader;
use crate::Secret;

/// The built-in server that offers registered data sources to agents. Reached
/// only with a scoped grant, never by an `mcp` addon.
pub const DATASOURCES_MCP: &str = "datasources";
/// The built-in server for the shared memory; granted by `brain_access` only.
pub const BRAIN_MCP: &str = "brain";

macro_rules! groups {
    ($( $(#[$meta:meta])* $field:ident: $ty:ident ),* $(,)?) => {
        /// The configuration of a carrier process.
        #[derive(Debug, Clone)]
        pub struct Settings {
            $( $(#[$meta])* pub $field: $ty, )*
            /// Things that work but are probably not meant; log them at startup.
            pub warnings: Vec<String>,
        }

        impl Settings {
            fn read(r: &mut Reader<'_>) -> Self {
                Self { $( $field: $ty::read(r), )* warnings: Vec::new() }
            }
        }
    };
}

groups! {
    app: App,
    error_reporting: ErrorReporting,
    run_ownership: RunOwnership,
    schedules: Schedules,
    instance_takeover: InstanceTakeover,
    oauth: OAuth,
    authorization: Authorization,
    login_script: LoginScript,
    service_auth: ServiceAuth,
    secrets: SecretsConfig,
    agents: Agents,
    chat: Chat,
    chat_sessions: ChatSessions,
    agent_grants: AgentGrants,
    runners: Runners,
    quota: Quota,
    mcp: Mcp,
    script_sandbox: ScriptSandbox,
    slack: Slack,
    github: GitHub,
    sentry: Sentry,
    brain: Brain,
    pubsub: PubSub,
    google: GoogleWorkspace,
    llm: Llm,
    openhands: OpenHands,
    definition_repos: DefinitionRepos,
    mongodb: MongoDb,
    streams: Streams,
    step_outputs: StepOutputs,
    datasources: DataSources,
    approvals: Approvals,
    sheets_compute: SheetsCompute,
}

pub(crate) fn invalid(problems: &[String]) -> Error {
    Error::Invalid(format!("invalid configuration:\n- {}", problems.join("\n- ")))
}

impl Settings {
    /// Parse the settings. Every problem is reported in the one error.
    pub fn from_vars(vars: impl IntoIterator<Item = (String, String)>) -> Result<Self> {
        let vars: BTreeMap<String, String> = vars.into_iter().collect();
        let mut reader = Reader::new(&vars);
        let mut settings = Self::read(&mut reader);
        reader.problems.extend(settings.contradictions());
        reader.warnings.extend(settings.undeclared_mcp_servers(reader.vars()));
        reader.warnings.extend(unused::warnings(reader.vars()));
        if reader.problems.is_empty() {
            settings.warnings = reader.warnings;
            Ok(settings)
        } else {
            Err(invalid(&reader.problems))
        }
    }

    /// Settings that are fine alone but not together.
    fn contradictions(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.login_script.inline.is_some() && self.login_script.path.is_some() {
            problems.push("Set AUTH_LOGIN_SCRIPT or AUTH_LOGIN_SCRIPT_PATH, not both".to_owned());
        }
        if self.oauth.enabled && self.oauth.jwks_url.is_none() && self.oauth.issuer.is_none() {
            problems.push("OAUTH_ENABLED needs OAUTH_JWKS_URL or OAUTH_ISSUER".to_owned());
        }
        if self.streams.backend == StreamBackend::Gcs && self.streams.gcs_bucket.is_none() {
            problems.push("STREAM_BACKEND=gcs needs STREAM_GCS_BUCKET".to_owned());
        }
        if self.instance_takeover.enabled == Some(true) && self.mongodb.backend != WorkflowBackend::MongoDb {
            problems.push("INSTANCE_TAKEOVER_ENABLED needs WORKFLOW_BACKEND=mongodb".to_owned());
        }
        if let Err(e) = self.integration_local_key() {
            problems.push(e.to_string());
        }
        if let Err(e) = self.mongodb_uri() {
            problems.push(e.to_string());
        }
        problems
    }

    /// `MCP_<NAME>_ENABLED` once declared a server by itself and does nothing now.
    fn undeclared_mcp_servers(&self, vars: &BTreeMap<String, String>) -> Vec<String> {
        let own = ["DATASOURCES", "INTEGRATIONS", "BROKER", "MANAGEMENT"];
        let declared: Vec<_> = self.mcp.declared.iter().map(|i| i.name.to_uppercase().replace('-', "_")).collect();
        vars.iter()
            .filter(|(_, v)| matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
            .filter_map(|(k, _)| Some((k, k.strip_prefix("MCP_")?.strip_suffix("_ENABLED")?)))
            .filter(|(_, name)| !own.contains(name) && !declared.iter().any(|d| d == name))
            .map(|(k, name)| {
                format!("{k} has no effect: declare the server '{}' in MCP_INTEGRATIONS", name.to_lowercase())
            })
            .collect()
    }

    /// The URI to connect to MongoDB with. With `MONGODB_AUTH=gcp-oidc` the
    /// driver obtains an ID token for the audience from the metadata server.
    pub fn mongodb_uri(&self) -> Result<Secret> {
        let uri = self.mongodb.uri.expose();
        if self.mongodb.auth == MongoAuth::Uri {
            return Ok(self.mongodb.uri.clone());
        }
        let Some(audience) = &self.mongodb.oidc_audience else {
            return Err(Error::Invalid("MONGODB_AUTH=gcp-oidc needs MONGODB_OIDC_AUDIENCE".into()));
        };
        let address = uri.split_once("://").map_or(uri, |(_, rest)| rest);
        let authority = address.split(['/', '?']).next().unwrap_or_default();
        if authority.rsplit_once('@').is_some_and(|(user, _)| user.contains(':')) {
            return Err(Error::Invalid("MONGODB_AUTH=gcp-oidc: MONGODB_URI must not carry a password".into()));
        }
        let separator = match (uri.contains('?'), address.contains('/')) {
            (true, _) => "&",
            (false, true) => "?",
            (false, false) => "/?",
        };
        let audience: String = url::form_urlencoded::byte_serialize(audience.as_bytes()).collect();
        Ok(Secret::new(format!(
            "{uri}{separator}authMechanism=MONGODB-OIDC&authMechanismProperties=ENVIRONMENT:gcp,TOKEN_RESOURCE:{audience}"
        )))
    }

    pub fn instance_takeover_active(&self) -> bool {
        self.instance_takeover.enabled.unwrap_or(
            self.instance_takeover.cloud_run_service.is_some() && self.mongodb.backend == WorkflowBackend::MongoDb,
        )
    }

    /// Key of `/mcp/datasources` grants. `None`: no grant can be made or
    /// accepted, so no data source is reachable for agents.
    pub fn datasource_grant_key(&self) -> Option<&Secret> {
        self.mcp.datasource_grant_signing_key.as_ref().or(self.mcp.datasources_api_key.as_ref())
    }

    pub fn callback_grant_key(&self) -> Option<&Secret> {
        self.agent_grants.callback_signing_key.as_ref().or_else(|| self.datasource_grant_key())
    }

    pub fn brain_grant_key(&self) -> Option<&Secret> {
        self.brain.grant_signing_key.as_ref().or_else(|| self.datasource_grant_key())
    }

    /// The KMS key for secrets typed into an integration's UI: its own, else
    /// the shared one, else the data sources'.
    pub fn integration_kms_key<'a>(&'a self, own: Option<&'a str>) -> Option<&'a str> {
        own.or(self.datasources.integration_kms_key.as_deref()).or(self.datasources.secret_kms_key.as_deref())
    }

    /// What encrypts these secrets where no KMS key is set.
    pub fn integration_local_key(&self) -> Result<Option<LocalKey>> {
        let key = self.datasources.integration_local_key.as_ref();
        key.map(|key| LocalKey::parse(key.expose()))
            .transpose()
            .map_err(|e| Error::Invalid(format!("INTEGRATION_SECRET_LOCAL_KEY {e}")))
    }

    /// Where a spawned (local, docker or k8s) agent reaches carrier.
    pub fn agent_facing_url(&self) -> &str {
        self.agents.callback_url.as_deref().unwrap_or(&self.app.base_url).trim_end_matches('/')
    }

    /// Where a runner, a machine outside the cluster, reaches carrier.
    pub fn runner_facing_url(&self) -> &str {
        self.app.base_url.trim_end_matches('/')
    }

    /// Where carrier reaches itself, without the ingress.
    pub fn loopback_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.app.port)
    }

    /// `Host` values `/mcp/datasources` and `/mcp/brain` accept besides
    /// loopback; `host:*` stands for any port.
    pub fn agent_mcp_allowed_hosts(&self) -> Vec<String> {
        if let Some(hosts) = &self.mcp.datasources_allowed_hosts {
            return hosts.clone();
        }
        let mut hosts: Vec<String> = Vec::new();
        for url in [self.agent_facing_url(), self.runner_facing_url()] {
            let Ok(url) = Url::parse(url) else { continue };
            let Some(host) = url.host_str() else { continue };
            let own = url.port().map_or_else(|| host.to_owned(), |port| format!("{host}:{port}"));
            for form in [own, host.to_owned(), format!("{host}:*")] {
                if !hosts.contains(&form) {
                    hosts.push(form);
                }
            }
        }
        hosts
    }

    /// Every MCP server, enabled or not: the built-in data source bridge and
    /// the declared ones, which win over a built-in one of the same name.
    pub fn mcp_integrations(&self) -> Vec<McpIntegration> {
        let bridge = McpIntegration {
            enabled: self.mcp.datasources_enabled,
            auth: if self.mcp.datasources_api_key.is_some() { McpAuth::Bearer } else { McpAuth::None },
            api_key: self.mcp.datasources_api_key.clone(),
            eager_start: false,
            url_from: McpUrlFrom::SelfDatasources,
            ..McpIntegration::new(DATASOURCES_MCP)
        };
        let mut all = vec![bridge];
        for declared in &self.mcp.declared {
            match all.iter_mut().find(|i| i.name == declared.name) {
                Some(existing) => existing.clone_from(declared),
                None => all.push(declared.clone()),
            }
        }
        for item in all.iter_mut().filter(|i| i.url_from == McpUrlFrom::SelfDatasources) {
            let own = self.mcp.datasources_url.clone();
            item.url = own.or_else(|| Some(format!("{}/mcp/datasources", self.loopback_url())));
            if item.agent_url.as_ref().is_none_or(String::is_empty) {
                item.agent_url = Some(format!("{}/mcp/datasources", self.agent_facing_url()));
            }
        }
        all
    }

    /// Variables some tool claims. They are kept out of what is forwarded to
    /// every agent, so a tool's secret reaches an agent only with the tool.
    pub fn tool_env_names(&self) -> Vec<&str> {
        let specs = self.agents.tools.values().flat_map(|t| &t.env);
        let mut names: Vec<_> =
            specs.flat_map(|(name, spec)| [Some(name.as_str()), spec.from_config.as_deref()]).flatten().collect();
        names.sort_unstable();
        names.dedup();
        names
    }
}

#[cfg(test)]
mod tests;

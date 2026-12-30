//! The configuration for whoever got the work, with grants bound to them.

use std::collections::BTreeMap;
use std::fmt;

use carrier_core::integrations::McpTransport;
use carrier_core::model::BrainAccess;
use carrier_core::{json, Object, Value};

use super::{AgentSetup, Credential, LlmVariable, McpServer};
use crate::ports::{Binding, GrantScope, Grants};

/// Who gets the configuration, and at which address it reaches carrier.
#[derive(Debug, Clone)]
pub struct Audience {
    pub scope: GrantScope,
    pub base_url: String,
}

impl Audience {
    /// A machine outside carrier's infrastructure gets scoped grants only.
    fn external(&self) -> bool {
        matches!(self.scope.binding, Binding::Runner { .. })
    }
}

/// An MCP server as the agent dials it. Holds secrets.
#[derive(Clone, PartialEq)]
pub struct IssuedServer {
    pub name: String,
    pub transport: McpTransport,
    pub url: String,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub token: Option<String>,
}

impl fmt::Debug for IssuedServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedServer").field("name", &self.name).field("url", &self.url).finish_non_exhaustive()
    }
}

/// The configuration ready to be handed to one agent. Holds secrets.
#[derive(Clone, Default)]
pub struct Issued {
    /// `agent_config` of the HTTP protocol, `_meta.carrier` of ACP.
    pub config: Object,
    pub servers: Vec<IssuedServer>,
    /// Servers a machine outside carrier may not have.
    pub withheld: Vec<String>,
}

impl AgentSetup {
    /// Mint the grants for `audience`. A grant that cannot be minted removes
    /// what needed it, and never fails the step.
    pub async fn issue(&self, grants: &dyn Grants, audience: &Audience) -> Issued {
        let Audience { scope, base_url } = audience;
        let base = base_url.trim_end_matches('/');
        let failed = |what: &str, error: &dyn std::fmt::Display| {
            tracing::error!(run = scope.run_id, agent = scope.agent_id, %error, "could not mint the {what} grant, access withheld");
        };
        let mut broker = None;
        if !self.broker.mcp.is_empty() || !self.broker.llm.is_empty() {
            broker = grants.broker(scope, &self.broker).await.map_err(|e| failed("broker", &e)).ok();
        }
        let mut data_sources = None;
        if !self.data_sources.is_empty() {
            data_sources = grants.data_sources(scope, &self.data_sources).await.unwrap_or_else(|e| {
                failed("data source", &e);
                None
            });
        }
        let mut brain = None;
        if self.brain != BrainAccess::None {
            let team_id = self.brain_team.clone().or_else(|| scope.team_id.clone());
            let scope = GrantScope { team_id, ..scope.clone() };
            brain = grants.brain(&scope, self.brain, &self.brain_prefixes).await.unwrap_or_else(|e| {
                failed("shared memory", &e);
                None
            });
        }

        let external = audience.external();
        let mut issued = Issued::default();
        let mut entries = Vec::new();
        for server in &self.mcp_servers {
            let (token, url) = match &server.credential {
                Credential::Raw(_) if external => {
                    issued.withheld.push(server.name.clone());
                    continue;
                }
                Credential::Raw(token) => (Some(token.clone()), server.url.clone()),
                Credential::None => (None, server.url.clone()),
                Credential::Broker => (broker.clone(), Some(format!("{base}/mcp/proxy/{}", server.name))),
                Credential::DataSources | Credential::Brain => {
                    let token = if server.credential == Credential::Brain { &brain } else { &data_sources };
                    (token.clone(), Some(format!("{base}/mcp/{}", server.name)))
                }
            };
            if token.is_none() && server.credential != Credential::None {
                continue;
            }
            let issued_server = IssuedServer {
                name: server.name.clone(),
                transport: server.transport,
                url: url.unwrap_or_default(),
                command: server.command.clone(),
                env: server.env.clone(),
                token,
            };
            entries.push(config_entry(server, &issued_server));
            issued.servers.push(issued_server);
        }

        let mut credentials = Object::new();
        for (name, variable) in &self.credentials {
            let value = match (variable, &broker) {
                (LlmVariable::Value(value), _) if !external => value.clone(),
                (LlmVariable::Grant, Some(grant)) => grant.clone(),
                (LlmVariable::ProxyUrl(provider), Some(_)) => format!("{base}/llm-proxy/{provider}"),
                _ => continue,
            };
            credentials.insert(name.clone(), value.into());
        }
        let (mut extra, mut model) = (self.extra.clone(), self.model.clone());
        if let (Some((provider, default_model)), Some(_)) = (&self.llm, &broker) {
            if self.broker.llm.contains_key(provider) {
                // The grant is a key for carrier's proxy, not for the provider.
                extra.insert("llm_base_url".into(), format!("{base}/llm-proxy/{provider}").into());
                // Without a model, an agent picks one of a provider it knows
                // and takes the grant there. A machine has a model of its own.
                if !external && !carrier_expr::truthy(&model) {
                    model = default_model.clone().into();
                }
            }
        }
        let mut tools = self.tools.clone();
        if external {
            for tool in &mut tools {
                tool.insert("env".into(), json!({}));
            }
        }
        let prompt = Some(&self.system_prompt).filter(|p| !p.is_empty());
        let config = json!({
            "system_prompt": prompt, "model": model, "tools": tools, "blocked_commands": self.blocked_commands,
            "mcp_servers": entries, "extra": extra, "expected_output_fields": self.expected_fields,
        });
        issued.config = config.as_object().cloned().unwrap_or_default();
        if !external || !credentials.is_empty() {
            issued.config.insert("credentials".into(), credentials.into());
        }
        if !external {
            issued.config.insert("env_vars".into(), json!(self.env_vars));
        }
        issued
    }
}

/// `mcp_servers` entry of `agent_config`.
fn config_entry(server: &McpServer, issued: &IssuedServer) -> Value {
    let mut entry = json!({ "name": issued.name, "transport": issued.transport, "env": issued.env });
    if server.transport == McpTransport::Stdio {
        entry["command"] = json!(issued.command);
        entry["prestart_http"] = server.prestart_http.into();
    } else {
        entry["url"] = issued.url.clone().into();
    }
    if let Some(token) = &issued.token {
        entry["api_key"] = token.clone().into();
    }
    if server.credential == Credential::Broker {
        entry["brokered"] = true.into();
    }
    if server.git_credentials {
        // The proxy's git credential helper asks `<url>/git-credentials`.
        entry["git_credentials"] = json!({ "host": "github.com" });
    }
    entry
}

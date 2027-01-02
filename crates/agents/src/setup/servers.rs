//! Which MCP servers an agent gets: those of its add-ons, data sources and the
//! shared memory.

use std::collections::BTreeMap;

use carrier_core::integrations::{McpAuth, McpIntegration, McpTransport};
use carrier_core::model::{AgentAddon, AgentDefinition, BrainAccess, ServerSetting};
use carrier_core::{json, Object, Result, Value};

use super::access::{AccessLimit, EffectiveAccess};
use super::read_only::{may_write_unseen, reading};
use super::registry::{self, Registry, BRAIN, DATASOURCES};
use super::{prompts, AgentSetup, Credential, McpServer, SetupContext, Sources};

impl AgentSetup {
    pub(super) async fn add_mcp_servers(
        &mut self,
        agent: &AgentDefinition,
        ctx: &SetupContext,
        from: Sources<'_>,
    ) -> Result<()> {
        self.add_capabilities(agent, ctx, from).await?;
        let mut unknown = Vec::new();
        for (name, setting) in enabled_servers(agent) {
            if self.required.iter().any(|given| given == name) {
                // An add-on must not widen what the capability allows.
                continue;
            }
            if name == BRAIN || name == DATASOURCES {
                tracing::warn!(
                    agent = agent.id,
                    server = name,
                    "granted by its own add-on or access level only, never by an mcp add-on"
                );
                continue;
            }
            let reachable = |i: &&McpIntegration| i.name == name && i.enabled && i.has_target();
            let Some(server) = from.registry.mcp.iter().find(reachable) else {
                unknown.push(name);
                continue;
            };
            if ctx.github_read_only && may_write_unseen(server) {
                tracing::info!(agent = agent.id, server = name, "MCP server withheld: it could write to a git host");
                continue;
            }
            let own = match setting {
                ServerSetting::Enabled(_) => None,
                ServerSetting::Access(level) => Some(AccessLimit::parse(&Value::Object(level.clone())).ok()),
            };
            let of_use = ctx.mcp_access.iter().filter_map(|limits| limits.get(name));
            let layers = own.iter().map(Option::as_ref).chain(of_use.map(Option::as_ref));
            match EffectiveAccess::of(layers) {
                Err(reason) => tracing::info!(agent = agent.id, server = name, reason, "MCP server withheld"),
                Ok(access) => self.add_mcp_server(agent, server, access, ctx, from).await?,
            }
        }
        if !unknown.is_empty() {
            tracing::warn!(
                agent = agent.id,
                ?unknown,
                "MCP servers are not declared in MCP_INTEGRATIONS (or unreachable), ignored"
            );
        }
        Ok(())
    }

    pub(super) async fn add_mcp_server(
        &mut self,
        agent: &AgentDefinition,
        server: &McpIntegration,
        access: EffectiveAccess,
        ctx: &SetupContext,
        from: Sources<'_>,
    ) -> Result<()> {
        let name = &server.name;
        if server.brokered() && from.grants.broker_active() {
            self.add_brokered(server, access, ctx);
            return Ok(());
        }
        if server.broker_only() {
            tracing::warn!(
                agent = agent.id,
                server = name,
                "only reachable through the credential broker (MCP_BROKER_ENABLED and a grant signing key), skipped"
            );
            return Ok(());
        }
        if access.narrows() {
            // Carrier never sees the calls of a direct server.
            tracing::warn!(
                agent = agent.id,
                server = name,
                "narrowed access cannot be enforced without the broker, withheld"
            );
            return Ok(());
        }
        let mut entry = McpServer {
            name: name.clone(),
            transport: server.transport,
            env: server.resolve_env(from.secrets).await?,
            ..McpServer::default()
        };
        if server.transport == McpTransport::Stdio {
            entry.command = server.command.iter().chain(&server.args).cloned().collect();
            entry.prestart_http = server.prestart_http;
        } else {
            entry.url = server.url_for_agents().map(str::to_owned);
            entry.credential = server.resolve_api_key(from.secrets).await?.map_or(Credential::None, Credential::Raw);
        }
        self.mcp_servers.push(entry);
        Ok(())
    }

    /// The agent gets carrier's proxy and a grant, never the credential.
    pub(super) fn add_brokered(&mut self, server: &McpIntegration, access: EffectiveAccess, ctx: &SetupContext) {
        let repositories = ctx.github_repositories.as_slice();
        let name = server.name.clone();
        let github = server.auth == McpAuth::GithubApp;
        // Clone credentials are for listed repositories only, never for
        // everything the installation covers.
        let git_offered = server.git_read_enabled() && !repositories.is_empty();
        let git = git_offered && access.git_read;
        self.mcp_servers.push(McpServer {
            name: name.clone(),
            credential: Credential::Broker,
            git_credentials: git,
            ..McpServer::default()
        });
        let ceiling = server.allowed_tools.clone().filter(|t| !t.is_empty());
        self.broker.mcp.insert(name.clone(), ceiling.unwrap_or_else(|| vec!["*".into()]));
        if !access.tool_layers.is_empty() {
            self.broker.mcp_layers.insert(name.clone(), access.tool_layers);
        }
        let mut options = Object::new();
        if github && !repositories.is_empty() {
            options.insert("repositories".into(), json!(repositories));
            if let Some(app) = ctx.github_fallback_app.as_ref().filter(|_| !ctx.github_read_only) {
                options.insert("fallback_app".into(), json!(app));
                if let Some(workflow) = &ctx.workflow {
                    options.insert("fallback_app_for".into(), json!(workflow));
                }
            }
        }
        let permissions = match access.permissions {
            limits if ctx.github_read_only => Some(reading(limits.as_ref())),
            limits => limits,
        };
        if let Some(permissions) = permissions.filter(|_| github) {
            options.insert("permissions".into(), json!(permissions));
        }
        if git_offered && !git {
            options.insert("git_read".into(), false.into());
        }
        if !options.is_empty() {
            self.broker.mcp_opts.insert(name, options);
        }
        if git {
            self.tell(&prompts::git_access(repositories));
        }
    }

    pub(super) fn add_data_sources(&mut self, agent: &AgentDefinition, ctx: &SetupContext, registry: &Registry) {
        let own = agent.addons.iter().filter_map(|a| match a {
            AgentAddon::Datasource { source_id, allowed_operations, .. } => Some((source_id, allowed_operations)),
            _ => None,
        });
        let mut granted: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (source, operations) in own.chain(&ctx.data_sources) {
            let known = granted.entry(source.trim().to_owned()).or_default();
            for operation in operations.iter().map(|o| o.trim()).filter(|o| !o.is_empty()) {
                if !known.iter().any(|k| k == operation) {
                    known.push(operation.to_owned());
                }
            }
        }
        granted.retain(|source, operations| !source.is_empty() && !operations.is_empty());
        if granted.is_empty() {
            return;
        }
        if !registry.data_sources {
            tracing::warn!(agent = agent.id, "data source add-ons grant nothing: MCP_DATASOURCES_ENABLED is off");
            return;
        }
        self.data_sources = granted;
        self.mcp_servers.push(McpServer {
            name: DATASOURCES.into(),
            credential: Credential::DataSources,
            ..McpServer::default()
        });
    }

    pub(super) async fn add_brain(
        &mut self,
        agent: &AgentDefinition,
        ctx: &SetupContext,
        from: Sources<'_>,
    ) -> Result<()> {
        let access = agent.brain_access.min(ctx.brain_access);
        if access == BrainAccess::None {
            return Ok(());
        }
        let Some(namespace) = from.memory.namespace(ctx.brain_team.as_deref().or(ctx.team_id.as_deref())).await? else {
            tracing::warn!(agent = agent.id, ?access, "shared memory access requested but gbrain is not configured");
            return Ok(());
        };
        if access == BrainAccess::Write {
            for requested in &ctx.brain_write_prefixes {
                let allowed = &from.registry.brain_prefixes_allowed;
                // A prefix inside an allowed one is narrower, so allowed too.
                match registry::brain_prefix(requested).filter(|p| allowed.iter().any(|a| p.starts_with(a.as_str()))) {
                    Some(prefix) if !self.brain_prefixes.contains(&prefix) => self.brain_prefixes.push(prefix),
                    Some(_) => {}
                    None => tracing::warn!(
                        agent = agent.id,
                        prefix = requested,
                        "brain write prefix is not in GBRAIN_WRITE_PREFIXES_ALLOWED, dropped"
                    ),
                }
            }
        }
        self.brain = access;
        self.brain_team.clone_from(&ctx.brain_team);
        let namespace = Some(namespace.trim_matches('/')).filter(|n| !n.is_empty()).unwrap_or("carrier").to_owned();
        self.tell(&prompts::shared_memory(access, &namespace, &self.brain_prefixes));
        self.mcp_servers.push(McpServer { name: BRAIN.into(), credential: Credential::Brain, ..McpServer::default() });
        Ok(())
    }
}

fn enabled_servers(agent: &AgentDefinition) -> impl Iterator<Item = (&str, &ServerSetting)> {
    let servers = agent.addons.iter().filter_map(|a| match a {
        AgentAddon::Mcp { servers, .. } => Some(servers),
        _ => None,
    });
    let on = |setting: &ServerSetting| match setting {
        ServerSetting::Enabled(on) => *on,
        ServerSetting::Access(level) => level.get("enabled") != Some(&Value::Bool(false)),
    };
    servers.flatten().filter(move |(_, s)| on(s)).map(|(name, s)| (name.as_str(), s))
}

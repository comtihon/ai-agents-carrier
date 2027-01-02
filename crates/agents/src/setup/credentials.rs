//! Which LLM credentials, command-line tools and variables an agent gets.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::integrations::{ApiStyle, LlmAuth, LlmIntegration};
use carrier_core::model::{AgentAddon, AgentDefinition};
use carrier_core::{json, Result};

use super::read_only::{is_of_git_host, reading};
use super::registry::{lookup, ToolEnv};
use super::{AgentSetup, EnvVar, LlmVariable, SetupContext, Sources};

impl AgentSetup {
    pub(super) async fn add_credentials(&mut self, ctx: &SetupContext, from: Sources<'_>) -> Result<()> {
        let brokered = from.grants.broker_active();
        for llm in &from.registry.llms {
            let key = match llm.auth {
                LlmAuth::GoogleAdc => None,
                LlmAuth::ApiKey => lookup(from.secrets, &llm.api_key_name()).await?,
            };
            if brokered && (key.is_some() || llm.auth == LlmAuth::GoogleAdc) {
                for (name, variable) in proxied_llm(llm) {
                    self.credentials.entry(name).or_insert(variable);
                }
                let models = if llm.allowed_models.is_empty() { vec!["*".into()] } else { llm.allowed_models.clone() };
                self.broker.llm.insert(llm.name.clone(), models);
            } else if let Some(key) = key {
                self.credentials.insert(llm.api_key_name(), LlmVariable::Value(key));
            }
        }
        for name in from.registry.forwarded_keys.iter().filter(|name| !ctx.withholds(name)) {
            if !self.credentials.contains_key(name) {
                self.credentials
                    .extend(lookup(from.secrets, name).await?.map(|v| (name.clone(), LlmVariable::Value(v))));
            }
        }
        for name in from.registry.claimed_by_tools() {
            self.credentials.remove(name);
        }
        Ok(())
    }

    pub(super) async fn add_tools(
        &mut self,
        agent: &AgentDefinition,
        ctx: &SetupContext,
        from: Sources<'_>,
    ) -> Result<()> {
        let mut enabled: BTreeSet<&str> = BTreeSet::new();
        for addon in &agent.addons {
            if let AgentAddon::Tools { tools, .. } = addon {
                enabled.extend(tools.iter().filter(|(_, on)| **on).map(|(name, _)| name.as_str()));
            }
        }
        // The launcher of a granted stdio server must stay usable although an
        // ungranted tool names the same binary.
        let mut granted: BTreeSet<String> =
            self.mcp_servers.iter().filter_map(|s| s.command.first().cloned()).collect();
        let mut tokens: BTreeMap<String, Option<String>> = BTreeMap::new();
        for (name, spec) in &from.registry.tools {
            if !enabled.remove(name.as_str()) {
                continue;
            }
            granted.extend(spec.command.clone());
            // Any variable of such a tool may hold its credential.
            let names = [Some(name), spec.command.as_ref(), spec.bash_match.as_ref()];
            let is_withheld = names.into_iter().flatten().any(|name| ctx.withholds(name));
            let mut env: BTreeMap<&str, String> = BTreeMap::new();
            for (variable, source) in &spec.env {
                let value = match source {
                    ToolEnv { github_app: true, permissions, .. } => {
                        let permissions = match permissions {
                            wanted if ctx.github_read_only => Some(reading(wanted.as_ref())),
                            wanted => wanted.clone(),
                        };
                        let key = json!(permissions).to_string();
                        if !tokens.contains_key(&key) {
                            let repositories = Some(ctx.github_repositories.as_slice()).filter(|r| !r.is_empty());
                            let token = from.github.token(repositories, permissions.as_ref()).await;
                            let token = token.unwrap_or_else(|error| {
                                tracing::warn!(agent = agent.id, tool = name, %error, "no GitHub App token for the tool, variable left unset");
                                None
                            });
                            tokens.insert(key.clone(), token);
                        }
                        tokens.get(&key).cloned().flatten()
                    }
                    ToolEnv { from_config, .. }
                        if is_withheld
                            || ctx.withholds(variable)
                            || from_config.as_ref().is_some_and(|key| ctx.withholds(key)) =>
                    {
                        tracing::info!(
                            agent = agent.id,
                            tool = name,
                            variable,
                            "withheld: it could write to a git host"
                        );
                        None
                    }
                    ToolEnv { value: Some(value), .. } => Some(value.clone()),
                    ToolEnv { from_config: Some(key), .. } => lookup(from.secrets, key).await?,
                    _ => None,
                };
                env.extend(value.map(|v| (variable.as_str(), v)));
            }
            let label = if spec.label.is_empty() { name } else { &spec.label };
            let entry = json!({
                "name": name, "label": label, "description": spec.description, "command": spec.command, "env": env,
                "bash_match": spec.bash_match, "cli_tools": spec.cli_tools, "workspace_hook": spec.workspace_hook,
            });
            self.tools.extend(entry.as_object().cloned());
        }
        if !enabled.is_empty() {
            tracing::warn!(agent = agent.id, ?enabled, "tools are not declared in AGENT_TOOLS, ignored");
        }
        for command in from.registry.tools.values().filter_map(|t| t.command.as_ref()) {
            if !granted.contains(command) && !self.blocked_commands.contains(command) {
                self.blocked_commands.push(command.clone());
            }
        }
        Ok(())
    }

    pub(super) async fn add_env_vars(
        &mut self,
        agent: &AgentDefinition,
        ctx: &SetupContext,
        from: Sources<'_>,
    ) -> Result<()> {
        for entry in &ctx.env_vars {
            let name = entry.name.trim();
            let value = match entry {
                _ if name.is_empty() => continue,
                EnvVar { from_config, .. }
                    if ctx.withholds(name) || from_config.as_ref().is_some_and(|key| ctx.withholds(key)) =>
                {
                    continue
                }
                EnvVar { from_config: Some(key), .. } if from.registry.forwarded_keys.contains(key) => {
                    lookup(from.secrets, key).await?
                }
                EnvVar { from_config: Some(key), .. } => {
                    tracing::warn!(
                        agent = agent.id,
                        variable = name,
                        key,
                        "env_vars.from_config is not in AGENT_FORWARDED_CONFIG_KEYS, ignored"
                    );
                    None
                }
                EnvVar { value, .. } => value.as_ref().map(carrier_expr::python_str),
            };
            self.env_vars.extend(value.map(|v| (name.to_owned(), v)));
        }
        for (name, value) in
            [("META_LLM_PROVIDER", &from.registry.meta_llm_provider), ("META_LLM_MODEL", &from.registry.meta_llm_model)]
        {
            if let Some(value) = value.as_ref().filter(|v| !v.is_empty()) {
                self.env_vars.insert(name.into(), value.clone());
            }
        }
        Ok(())
    }
}

impl SetupContext {
    /// Whether the variable or secret `name` is a credential for a git host that
    /// carrier cannot limit to reading.
    fn withholds(&self, name: &str) -> bool {
        self.github_read_only && is_of_git_host(name)
    }
}

/// Variables that point an LLM SDK at carrier's proxy.
fn proxied_llm(llm: &LlmIntegration) -> Vec<(String, LlmVariable)> {
    let url = || LlmVariable::ProxyUrl(llm.name.clone());
    let mut variables = vec![(llm.api_key_name(), LlmVariable::Grant)];
    if llm.api_style() == ApiStyle::Anthropic {
        variables.push(("ANTHROPIC_BASE_URL".into(), url()));
        variables.push(("ANTHROPIC_API_KEY".into(), LlmVariable::Grant));
    } else {
        variables.push((format!("{}_BASE_URL", llm.name.to_uppercase().replace('-', "_")), url()));
    }
    variables
}

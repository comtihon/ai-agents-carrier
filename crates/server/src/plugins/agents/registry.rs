//! What the deployment offers agents, as `carrier-agents` reads it.

use std::collections::BTreeMap;

use carrier_agents::setup::access::{PermissionLevel, Permissions};
use carrier_agents::setup::{CliTimeout, CliTool, Registry, ToolEnv, ToolSpec, WorkspaceHook};
use carrier_config::settings::{AgentTool, AgentToolCli, AgentToolEnv, AgentToolHook};
use carrier_config::{Secrets, Settings};
use carrier_core::{Error, Result};

/// The declarations of the deployment. An unknown GitHub permission level is
/// refused: read as "no limit" it would widen the token.
pub fn registry(settings: &Settings, secrets: &Secrets) -> Result<Registry> {
    let mut tools = BTreeMap::new();
    for (name, spec) in &settings.agents.tools {
        let converted = tool(spec).map_err(|why| Error::Invalid(format!("AGENT_TOOLS: tool '{name}': {why}")))?;
        tools.insert(name.clone(), converted);
    }
    let (own, forwarded_keys): (Vec<_>, Vec<_>) =
        settings.agents.forwarded_config_keys.iter().cloned().partition(|name| !secrets.is_forwardable(name));
    if !own.is_empty() {
        tracing::warn!(keys = ?own, "AGENT_FORWARDED_CONFIG_KEYS names carrier's own credentials; agents do not get them");
    }
    Ok(Registry {
        mcp: settings.mcp_integrations(),
        llms: settings.llm.integrations.clone(),
        tools,
        forwarded_keys,
        llm_provider: settings.llm.default_provider.clone(),
        meta_llm_provider: settings.llm.meta_provider.clone(),
        meta_llm_model: Some(settings.llm.meta_model.clone()),
        data_sources: settings.mcp.datasources_enabled,
        brain_prefixes_allowed: settings.brain.write_prefixes_allowed.clone(),
    })
}

fn tool(spec: &AgentTool) -> Result<ToolSpec, String> {
    let mut env = BTreeMap::new();
    for (variable, source) in &spec.env {
        env.insert(variable.clone(), tool_env(source).map_err(|why| format!("variable '{variable}': {why}"))?);
    }
    Ok(ToolSpec {
        label: spec.label.clone(),
        description: spec.description.clone(),
        command: spec.command.clone(),
        env,
        bash_match: spec.bash_match.clone(),
        cli_tools: spec.cli_tools.iter().map(|(name, cli)| (name.clone(), cli_tool(cli))).collect(),
        workspace_hook: spec.workspace_hook.as_ref().map(hook),
    })
}

fn tool_env(spec: &AgentToolEnv) -> Result<ToolEnv, String> {
    Ok(ToolEnv {
        value: spec.value.as_ref().map(|value| value.expose().to_owned()),
        from_config: spec.from_config.clone(),
        github_app: spec.github_app,
        permissions: spec.permissions.as_ref().map(permissions).transpose()?,
    })
}

fn permissions(declared: &BTreeMap<String, String>) -> Result<Permissions, String> {
    let level = |(name, level): (&String, &String)| match level.as_str() {
        "read" => Ok((name.clone(), PermissionLevel::Read)),
        "write" => Ok((name.clone(), PermissionLevel::Write)),
        other => Err(format!("permission '{name}' must be 'read' or 'write', not '{other}'")),
    };
    declared.iter().map(level).collect()
}

fn timeout<const DEFAULT: u32>(seconds: u64) -> CliTimeout<DEFAULT> {
    CliTimeout(u32::try_from(seconds).unwrap_or(u32::MAX))
}

fn cli_tool(cli: &AgentToolCli) -> CliTool {
    CliTool {
        args: cli.args.clone(),
        required: cli.required.clone(),
        optional: cli.optional.clone(),
        cwd: cli.cwd.clone(),
        requires_files: cli.requires_files.clone(),
        timeout_seconds: timeout(cli.timeout_seconds),
        description: cli.description.clone(),
    }
}

fn hook(hook: &AgentToolHook) -> WorkspaceHook {
    WorkspaceHook {
        args: hook.args.clone(),
        requires_files: hook.requires_files.clone(),
        timeout_seconds: timeout(hook.timeout_seconds),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use carrier_config::FetchSecret;

    use super::*;

    struct NoVault;

    #[async_trait]
    impl FetchSecret for NoVault {
        async fn fetch(&self, name: &str) -> Result<String> {
            Err(Error::Unavailable(name.into()))
        }
    }

    fn read(vars: &[(&str, &str)]) -> Result<Registry> {
        let vars: carrier_config::Vars = vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        let settings = Settings::from_vars(vars.clone())?;
        registry(&settings, &Secrets::new(vars, Arc::new(NoVault))?)
    }

    #[test]
    fn tools_keep_their_limits() {
        let tools = r#"{"gh": {"command": "gh", "env": {"GH_TOKEN": {"github_app": true, "permissions": {"issues": "read"}}},
            "cli_tools": {"list": {"args": ["ls"], "timeout_seconds": 5}}, "workspace_hook": {"args": ["init"]}}}"#;
        let registry = read(&[("AGENT_TOOLS", tools)]).unwrap();
        let gh = &registry.tools["gh"];
        assert_eq!(gh.env["GH_TOKEN"].permissions, Some(Permissions::from([("issues".into(), PermissionLevel::Read)])));
        assert_eq!(
            (gh.cli_tools["list"].timeout_seconds.0, gh.workspace_hook.as_ref().unwrap().timeout_seconds.0),
            (5, 120)
        );
    }

    #[test]
    fn an_unknown_permission_level_is_refused() {
        let tools = r#"{"gh": {"env": {"T": {"github_app": true, "permissions": {"issues": "admin"}}}}}"#;
        let error = read(&[("AGENT_TOOLS", tools)]).unwrap_err().to_string();
        assert!(error.contains("tool 'gh'") && error.contains("'admin'"), "{error}");
    }

    #[test]
    fn carriers_own_credentials_are_not_forwarded() {
        let vars = [("AGENT_FORWARDED_CONFIG_KEYS", "NPM_TOKEN,AGENT_GRANT_SIGNING_KEY"), ("NPM_TOKEN", "t")];
        assert_eq!(read(&vars).unwrap().forwarded_keys, ["NPM_TOKEN"]);
    }
}

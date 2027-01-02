//! Tools an agent has by what it can do, not by the name of a server.
//!
//! An add-on that grants nothing is logged and left out. A capability is what
//! the agent was made for: without it the step fails and says what is missing.

use std::iter::once;

use carrier_core::integrations::{McpAuth, McpIntegration};
use carrier_core::model::AgentDefinition;
use carrier_core::{Error, Result};

use super::access::EffectiveAccess;
use super::read_only::may_write_unseen;
use super::{AgentSetup, Issued, SetupContext, Sources};

impl AgentSetup {
    pub(super) async fn add_capabilities(
        &mut self,
        agent: &AgentDefinition,
        ctx: &SetupContext,
        from: Sources<'_>,
    ) -> Result<()> {
        let Some(access) = agent.capabilities.git else { return Ok(()) };
        let cannot = |why: String| {
            Error::Conflict(format!("agent '{}' works on git repositories and cannot start: {why}", agent.id))
        };
        let git = from.git.server(access).await?;
        let git =
            git.ok_or_else(|| cannot("no git integration is configured; set one up under Integrations".into()))?;
        let name = git.name.as_str();
        let reachable = |i: &&McpIntegration| i.name == name && i.enabled && i.has_target();
        let Some(server) = from.registry.mcp.iter().find(reachable) else {
            return Err(cannot(format!(
                "the MCP server '{name}' is not declared in MCP_INTEGRATIONS, or switched off"
            )));
        };
        // The repositories and permissions of a grant narrow nothing but the
        // tokens of the App.
        if server.auth != McpAuth::GithubApp {
            return Err(cannot(format!(
                "the MCP server '{name}' does not sign in as the GitHub App, so nothing would keep the agent to the \
                 repositories it may use; give it `auth: github_app` in MCP_INTEGRATIONS (see docs/github.md)"
            )));
        }
        if ctx.github_read_only && may_write_unseen(server) {
            return Err(cannot(format!("the MCP server '{name}' cannot be limited to reading, as this work is")));
        }
        // Only the broker holds an agent to its access.
        if !from.grants.broker_active() {
            return Err(cannot(format!(
                "the MCP server '{name}' has to be reached through the credential broker (MCP_BROKER_ENABLED=true)"
            )));
        }
        let of_use = ctx.mcp_access.iter().filter_map(|limits| limits.get(name));
        let effective = EffectiveAccess::of(once(Some(&git.access)).chain(of_use.map(Option::as_ref)));
        let effective =
            effective.map_err(|why| cannot(format!("the step's access to '{name}' leaves nothing: {why}")))?;
        self.add_brokered(server, effective, ctx);
        self.required.push(git.name);
        Ok(())
    }

    /// Refuse a configuration without what [`Self::add_capabilities`] added: a
    /// grant that cannot be minted takes its servers away.
    pub(crate) fn check_issued(&self, issued: &Issued) -> Result<()> {
        let lacks = |name: &&String| !issued.servers.iter().any(|server| server.name == **name);
        match self.required.iter().find(lacks) {
            Some(name) => Err(Error::Conflict(format!(
                "carrier could not give the agent access to the MCP server '{name}', without which it cannot work: no \
                 grant could be signed (see the log and the signing key of agent grants)"
            ))),
            None => Ok(()),
        }
    }
}

//! The built-in agents: coder, validator and bug spotter.
//!
//! They know no git host; carrier gives them the tools of the integration that
//! is configured (see [`carrier_core::model::Capabilities`]). They are there
//! ("opened") from the moment something can use them, and then follow updates
//! of carrier, except for what an administrator chose. Like what an
//! integration ships they are seen by administrators only, and used by the
//! workflows of packs that name them.

use carrier_core::model::{AgentDefinition, Caller, Ownership, Visibility, WorkflowDefinition, GIT_ORIGIN};
use carrier_core::{Error, Result};
use chrono::Utc;

use super::privacy::{change_agent, open_to, uses};
use super::setups::{Installed, InstalledItem};
use super::IntegrationWorkflows;

const TEXTS: [&str; 3] =
    [include_str!("agents/coder.yaml"), include_str!("agents/validator.yaml"), include_str!("agents/bug-spotter.yaml")];

/// Their definitions, as this version of carrier has them.
pub fn builtin_agents() -> Result<Vec<AgentDefinition>> {
    let read = |text: &&str| {
        let agent: AgentDefinition =
            serde_norway::from_str(text).map_err(|e| Error::Internal(format!("built-in agent: {e}")))?;
        let ownership = Ownership { visibility: Visibility::Private, ..Ownership::default() };
        Ok(AgentDefinition { builtin: true, managed_by: Some(GIT_ORIGIN.to_owned()), ownership, ..agent })
    };
    TEXTS.iter().map(read).collect()
}

/// `agent` as `caller` opens it.
pub(super) fn opened_by(agent: &AgentDefinition, caller: &Caller) -> AgentDefinition {
    let mut agent = agent.clone();
    agent.ownership.owner_id = caller.subject().map(|subject| subject.id.clone());
    agent.ownership.owner_name = caller.subject().and_then(|subject| subject.name.clone());
    (agent.created_at, agent.updated_at) = (Some(Utc::now()), Some(Utc::now()));
    agent
}

impl IntegrationWorkflows {
    /// Make the built-in agents available: for administrators who want them
    /// without an integration, and for whatever sets up a whole installation.
    /// It starts nothing and changes none that is there. Refused before
    /// anything is written when somebody made an agent with one of the ids.
    pub async fn open_builtin_agents(&self, caller: &Caller) -> Result<Vec<InstalledItem>> {
        if !self.deps.access.can_manage_integration(caller, "git") {
            return Err(Error::Forbidden("Only a super admin may enable the built-in agents".into()));
        }
        let agents = builtin_agents()?;
        for agent in &agents {
            self.check_builtin_free(&agent.id).await?;
        }
        let mut opened = Vec::new();
        for agent in &agents {
            let outcome = self.insert_builtin(&opened_by(agent, caller)).await?;
            opened.push(InstalledItem { id: agent.id.clone(), outcome });
        }
        Ok(opened)
    }

    pub(super) async fn check_builtin_free(&self, id: &str) -> Result<()> {
        match self.deps.agents.get(id).await? {
            Some(stored) if !stored.is_configurable() => Err(Error::Conflict(format!(
                "there already is an agent '{id}' that somebody made; rename or delete it, then try again"
            ))),
            _ => Ok(()),
        }
    }

    pub(super) async fn insert_builtin(&self, agent: &AgentDefinition) -> Result<Installed> {
        match self.deps.agents.insert(agent).await {
            Ok(()) => Ok(Installed::Created),
            Err(Error::Conflict(_)) => {
                if let Err(why) = self.check_builtin_free(&agent.id).await {
                    tracing::warn!(agent = agent.id, %why, "a built-in agent was not created");
                }
                Ok(Installed::Kept)
            }
            Err(error) => Err(error),
        }
    }

    /// Open them where a git integration is configured, and bring those that
    /// are open up to date. Best effort: problems are logged, and the next
    /// start tries again.
    pub(super) async fn keep_builtin_agents(&self) {
        let agents = match builtin_agents() {
            Ok(agents) => agents,
            Err(error) => return tracing::error!(%error, "the built-in agents cannot be read"),
        };
        let has_git = self.has_git().await;
        for agent in &agents {
            if let Err(error) = self.keep_builtin(agent, has_git).await {
                tracing::error!(agent = agent.id, %error, "writing a built-in agent failed");
            }
        }
    }

    async fn has_git(&self) -> bool {
        for integration in self.integrations.iter().filter(|i| i.scopes.is_git()) {
            match integration.scopes.all_scopes().await {
                Ok(scopes) if scopes.is_empty() => {}
                Ok(_) => return true,
                Err(error) => {
                    tracing::warn!(integration = integration.scopes.name(), %error, "where the integration is configured is unknown");
                }
            }
        }
        false
    }

    async fn keep_builtin(&self, agent: &AgentDefinition, open: bool) -> Result<()> {
        if open {
            let opened = self.insert_builtin(&opened_by(agent, &Caller::System)).await?;
            if opened == Installed::Created {
                tracing::info!(agent = agent.id, "built-in agent opened");
                return Ok(());
            }
        }
        let renew = |stored: &mut AgentDefinition| {
            if !stored.is_configurable() {
                // Somebody's own agent that happens to have the id.
                return false;
            }
            let renewed = agent.clone().with_settings_of(stored);
            let changed = renewed != *stored;
            if changed {
                *stored = AgentDefinition { updated_at: Some(Utc::now()), ..renewed };
            }
            changed
        };
        change_agent(&*self.deps.agents, &agent.id, renew).await
    }

    /// Let `workflow` of a pack use the built-in agents it names, opening those
    /// that are not there yet.
    pub(super) async fn open_builtin_to(&self, workflow: &WorkflowDefinition) -> Result<()> {
        for agent in builtin_agents()?.iter().filter(|agent| uses(workflow, &agent.id)) {
            self.insert_builtin(&opened_by(agent, &Caller::System)).await?;
            let change = |agent: &mut AgentDefinition| agent.is_configurable() && open_to(agent, workflow);
            change_agent(&*self.deps.agents, &agent.id, change).await?;
        }
        Ok(())
    }
}

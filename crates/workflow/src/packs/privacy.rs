//! Who sees what an integration ships: its administrators.
//!
//! Workflows and agents of an integration are hidden from everybody else by
//! the visibility rules. They are stored as private on top, so that they may
//! use what is not public either, such as a runtime pool of their owner's team.
//! A workflow of a team or of another administrator may still name such an
//! agent, so the agent is granted to exactly the pack's workflows that do.

use carrier_core::model::{
    AgentDefinition, Grant, GrantAccess, GranteeType, Owned, Ownership, ResourceKind, Visibility, WorkflowDefinition,
};
use carrier_core::ports::{Repository, Versioned};
use carrier_core::{json, Error, Result};
use chrono::Utc;
use uuid::Uuid;

use super::{IntegrationWorkflows, Pack};
use crate::definition::change_stored;

/// Key-value namespace of "this shipped agent is not public by default any
/// more". Whoever publishes it afterwards meant to.
const NARROWED: &str = "integration_agents_narrowed";
/// How often to start over when others change the same agent.
const ATTEMPTS: usize = 10;

/// The agent as `pack` ships it, whatever its file says about sharing.
pub(super) fn as_shipped(pack: &Pack, agent: &AgentDefinition) -> AgentDefinition {
    let mut agent = agent.clone();
    agent.managed_by = Some(pack.managed_by());
    agent.ownership = Ownership { visibility: Visibility::Private, ..Ownership::default() };
    agent
}

pub(super) fn uses(workflow: &WorkflowDefinition, agent_id: &str) -> bool {
    workflow.references().iter().any(|used| used.kind == ResourceKind::Agent && used.id == agent_id)
}

/// Whether `stored` came with the pack. Earlier versions did not mark what they
/// created with the workflows; what a person made has an owner.
fn is_ours(pack: &Pack, stored: &AgentDefinition) -> bool {
    stored.managed_by.as_ref().map_or(stored.ownership.owner_id.is_none(), |by| *by == pack.managed_by())
}

/// Whether `workflow` is the private one of the owner of `agent`.
fn is_of_same_owner(agent: &AgentDefinition, workflow: &WorkflowDefinition) -> bool {
    let (theirs, own) = (&agent.ownership, &workflow.ownership);
    own.visibility == Visibility::Private && own.owner_id.is_some() && own.owner_id == theirs.owner_id
}

/// Let `workflow` use `agent`; whether that changed anything.
pub(super) fn open_to(agent: &mut AgentDefinition, workflow: &WorkflowDefinition) -> bool {
    let grants = &agent.ownership.grants;
    let has_grant = grants.iter().any(|g| g.grantee_type == GranteeType::Workflow && g.grantee_id == workflow.id);
    if has_grant || agent.ownership.visibility == Visibility::Public || is_of_same_owner(agent, workflow) {
        return false;
    }
    agent.ownership.grants.push(Grant {
        id: Uuid::new_v4().simple().to_string().chars().take(12).collect(),
        grantee_type: GranteeType::Workflow,
        grantee_id: workflow.id.clone(),
        grantee_name: Some(workflow.name.clone()),
        access: GrantAccess::Read,
        granted_by: None,
        granted_by_name: None,
        granted_at: Some(Utc::now()),
    });
    true
}

impl IntegrationWorkflows {
    /// Let `workflow` use the agents of the pack it names, and the built-in ones.
    pub(super) async fn open_agents(&self, pack: &Pack, workflow: &WorkflowDefinition) -> Result<()> {
        self.open_builtin_to(workflow).await?;
        for agent in &pack.agents {
            if uses(workflow, &agent.id) {
                let change = |agent: &mut AgentDefinition| is_ours(pack, agent) && open_to(agent, workflow);
                change_agent(&*self.deps.agents, &agent.id, change).await?;
            }
        }
        Ok(())
    }

    /// Leave what earlier versions installed for everybody to the administrators.
    /// What they changed about it stays. Best effort: problems are logged, and the next start tries again.
    pub(super) async fn narrow_installed(&self) {
        for integration in &self.integrations {
            let Some(pack) = &integration.pack else { continue };
            if let Err(error) = self.narrow_pack(pack).await {
                tracing::error!(integration = pack.integration, %error, "making what it ships private failed");
            }
        }
    }

    async fn narrow_pack(&self, pack: &Pack) -> Result<()> {
        // First the workflows: a public one could not use a private agent.
        let is_public = |w: &WorkflowDefinition| {
            w.managed_by == Some(pack.managed_by()) && w.ownership.visibility == Visibility::Public
        };
        let mut workflows = self.deps.workflows.list().await?;
        for workflow in &mut workflows {
            if !is_public(workflow) {
                continue;
            }
            let narrowed = |stored: Option<&WorkflowDefinition>| {
                let mut new = stored.filter(|stored| is_public(stored))?.clone();
                new.ownership.visibility = Visibility::Private;
                Some(new)
            };
            change_stored(&*self.deps.workflows, &workflow.id, narrowed).await?;
            workflow.ownership.visibility = Visibility::Private;
        }
        for agent in &pack.agents {
            if self.deps.values.get(NARROWED, &agent.id).await?.is_none() {
                self.narrow_agent(pack, &agent.id, &workflows).await?;
            }
        }
        Ok(())
    }

    async fn narrow_agent(&self, pack: &Pack, id: &str, workflows: &[WorkflowDefinition]) -> Result<()> {
        let Some(agent) = self.deps.agents.get(id).await?.filter(|agent| is_ours(pack, agent)) else {
            return self.remember_narrowed(id).await;
        };
        let users = workflows.iter().filter(|workflow| uses(workflow, id));
        let (ours, others): (Vec<_>, Vec<_>) =
            users.partition(|workflow| workflow.integration.as_ref() == Some(&pack.integration));
        let broken: Vec<&str> = others.iter().filter(|w| !is_of_same_owner(&agent, w)).map(|w| w.id.as_str()).collect();
        let stays_public = agent.ownership.visibility == Visibility::Public && !broken.is_empty();
        let narrow = |agent: &mut AgentDefinition| {
            if !is_ours(pack, agent) {
                return false;
            }
            let was_marked = agent.managed_by.replace(pack.managed_by()).is_some();
            if stays_public || agent.ownership.visibility != Visibility::Public {
                return !was_marked;
            }
            agent.ownership.visibility = Visibility::Private;
            for workflow in &ours {
                open_to(agent, workflow);
            }
            true
        };
        change_agent(&*self.deps.agents, id, narrow).await?;
        if stays_public {
            tracing::warn!(agent = id, workflows = ?broken, "other workflows use a shipped agent; it stays public for them");
            return Ok(());
        }
        self.remember_narrowed(id).await
    }

    async fn remember_narrowed(&self, agent_id: &str) -> Result<()> {
        self.deps.values.set(NARROWED, agent_id, json!({ "at": Utc::now() }), None).await
    }
}

/// Store what `change` makes of agent `id`, if it is there and `change` says
/// that it did anything.
pub(super) async fn change_agent(
    agents: &dyn Repository<AgentDefinition>,
    id: &str,
    change: impl Fn(&mut AgentDefinition) -> bool + Send + Sync,
) -> Result<()> {
    for _ in 0..ATTEMPTS {
        let Some(Versioned { mut item, version }) = agents.get_versioned(id).await? else { return Ok(()) };
        if !change(&mut item) || agents.replace_version(&item, &version).await? {
            return Ok(());
        }
    }
    Err(Error::Conflict(format!("agent '{id}' is being changed by others; try again")))
}

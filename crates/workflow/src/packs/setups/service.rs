//! Listing, applying and skipping setups.

use std::collections::BTreeSet;

use carrier_core::model::{AgentDefinition, Caller, WorkflowDefinition};
use carrier_core::selection::{choose, passed_over, Wanted};
use carrier_core::{json, Error, Object, Result};
use chrono::Utc;

use super::{
    Applied, Casting, Installed, InstalledItem, Need, NeedStatus, Offer, Scope, Selection, Setup, SetupView, SetupsView,
};
use crate::packs::{
    build, default_workflow, state_of, workflow_id, DefaultState, Integration, IntegrationWorkflows, Pack,
    PackWorkflow, GLOBAL,
};

/// Key-value namespace of "do not suggest the setups of this integration".
const SKIPPED: &str = "integration_setups_skipped";

fn owner(caller: &Caller) -> Option<&str> {
    caller.subject().map(|subject| subject.id.as_str())
}

/// For "changed by" of what an integration stores.
fn actor(caller: &Caller) -> Option<&str> {
    let subject = caller.subject()?;
    Some(subject.email.as_ref().or(subject.name.as_ref()).unwrap_or(&subject.id))
}

fn unique<'a>(items: impl Iterator<Item = &'a String>) -> Vec<&'a str> {
    let mut seen = BTreeSet::new();
    items.map(String::as_str).filter(|item| seen.insert(*item)).collect()
}

/// A shipped agent as `caller` installs it. It gets an owner, because everyone
/// may change a public one that belongs to nobody.
fn shipped(pack: &Pack, agent: &AgentDefinition, caller: &Caller) -> AgentDefinition {
    let mut agent = agent.clone();
    agent.managed_by = Some(pack.managed_by());
    agent.ownership.owner_id = owner(caller).map(str::to_owned);
    agent.ownership.owner_name = caller.subject().and_then(|subject| subject.name.clone());
    (agent.created_at, agent.updated_at) = (Some(Utc::now()), Some(Utc::now()));
    agent
}

impl IntegrationWorkflows {
    fn offer(&self, caller: &Caller, name: &str) -> Result<(&Integration, &Pack, &Offer)> {
        let integration = self.integration(name)?;
        self.require_manager(caller, name)?;
        match (&integration.pack, &integration.offer) {
            (Some(pack), Some(offer)) => Ok((integration, pack, offer)),
            _ => Err(Error::NotFound(format!("the {name} integration has nothing to set up"))),
        }
    }

    /// What the integration offers and how it stands for `scope`.
    pub async fn setups(&self, caller: &Caller, name: &str, scope: &Scope) -> Result<SetupsView> {
        let (integration, pack, offer) = self.offer(caller, name)?;
        let configured = integration.scopes.configured_scope(None).await?.is_some();
        let targets = if configured { offer.support.targets().await? } else { Vec::new() };
        let scope = Scope { targets: known_targets(&scope.targets, &targets)?, options: scope.options.clone() };
        let agents = self.agents_with(pack, caller).await?;
        let mut setups = Vec::new();
        for setup in offer.setups.iter() {
            let parts = offer.setups.with_included(std::slice::from_ref(&setup.key))?;
            let mut workflows = Vec::new();
            let mut workflow_owner = owner(caller).map(str::to_owned);
            for workflow in workflows_of(pack, &parts) {
                let stored = self.deps.workflows.get(&workflow_id(name, &workflow.default_key, GLOBAL)).await?;
                let row = default_workflow(pack, workflow, GLOBAL, stored.as_ref());
                if let Some(stored) = stored.filter(|_| row.state != DefaultState::Missing) {
                    workflow_owner = stored.ownership.owner_id;
                }
                workflows.push(row);
            }
            let needs = offer.support.needs(&unique(parts.iter().flat_map(|s| &s.needs)), &scope).await?;
            let there = workflows.iter().all(|w| w.state != DefaultState::Missing);
            setups.push(SetupView {
                key: setup.key.clone(),
                name: setup.name.clone(),
                description: setup.description.clone(),
                includes: setup.includes.clone(),
                installed: there && offer.support.has_rules(&rules_of(&parts)).await?,
                workflows,
                agents: castings(&parts, &agents, workflow_owner.as_deref()),
                needs,
            });
        }
        let skipped = self.deps.values.get(SKIPPED, name).await?.is_some();
        Ok(SetupsView {
            integration: name.to_owned(),
            label: integration.scopes.label().to_owned(),
            configured,
            skipped,
            suggested: configured && !skipped && !setups.iter().any(|s| s.installed),
            targets,
            setups,
        })
    }

    /// Remember whether the setups of an integration are suggested.
    pub async fn skip_setups(&self, caller: &Caller, name: &str, skipped: bool) -> Result<()> {
        self.offer(caller, name)?;
        if skipped {
            self.deps.values.set(SKIPPED, name, json!({"at": Utc::now()}), None).await
        } else {
            self.deps.values.delete(SKIPPED, name).await.map(drop)
        }
    }

    /// Install what `selection` names and is not there. Everything that could
    /// refuse it is looked at before anything is written.
    pub async fn apply_setups(&self, caller: &Caller, name: &str, selection: &Selection) -> Result<Applied> {
        let (integration, pack, offer) = self.offer(caller, name)?;
        if integration.scopes.configured_scope(None).await?.is_none() {
            let label = integration.scopes.label();
            return Err(Error::Conflict(format!("the {label} integration is not configured for this carrier")));
        }
        if selection.setups.is_empty() {
            return Err(Error::Invalid("select at least one setup".into()));
        }
        let parts = offer.setups.with_included(&selection.setups)?;
        let targets = known_targets(&selection.scope.targets, &offer.support.targets().await?)?;
        if targets.is_empty() {
            return Err(Error::Invalid("targets is empty: say where the workflows shall work".into()));
        }
        let scope = Scope { targets, options: selection.scope.options.clone() };
        let needs = unique(parts.iter().flat_map(|s| &s.needs));
        let blocking = |need: &Need| need.required && need.status != NeedStatus::Done;
        let missing: Vec<String> =
            offer.support.needs(&needs, &scope).await?.into_iter().filter(blocking).map(text).collect();
        if !missing.is_empty() {
            return Err(Error::Conflict(format!("not possible yet. {}", missing.join(" "))));
        }
        let rules = rules_of(&parts);
        offer.support.check_rules(&rules, &scope.targets).await?;
        let workflows = workflows_of(pack, &parts);
        let agents: Vec<&AgentDefinition> = pack.agents.iter().filter(|agent| is_used(agent, &parts)).collect();
        self.check_free(pack, &agents, &workflows).await?;

        let mut applied = Applied { setups: parts.iter().map(|s| s.key.clone()).collect(), ..Applied::default() };
        for agent in agents {
            let outcome = match self.deps.agents.insert(&shipped(pack, agent, caller)).await {
                Ok(()) => Installed::Created,
                Err(Error::Conflict(_)) => Installed::Kept,
                Err(error) => return Err(error),
            };
            applied.agents.push(InstalledItem { id: agent.id.clone(), outcome });
        }
        for workflow in workflows {
            applied.workflows.push(self.install(pack, workflow, caller).await?);
        }
        // Last: they start the workflows.
        applied.rules = offer.support.install_rules(&rules, &scope.targets, actor(caller)).await?;
        if selection.propose_changes {
            applied.proposals = offer.support.propose(&needs, &scope).await?;
        }
        let open = |need: &Need| need.status != NeedStatus::Done;
        applied.open_needs = offer.support.needs(&needs, &scope).await?.into_iter().filter(open).collect();
        self.skip_setups(caller, name, false).await?;
        tracing::info!(integration = name, setups = ?applied.setups, by = actor(caller), "setups were applied");
        Ok(applied)
    }

    async fn install(&self, pack: &Pack, workflow: &PackWorkflow, caller: &Caller) -> Result<InstalledItem> {
        let mut fresh = build(pack, workflow, GLOBAL, None);
        fresh.ownership.owner_id = owner(caller).map(str::to_owned);
        fresh.ownership.owner_name = caller.subject().and_then(|subject| subject.name.clone());
        let outcome = match self.deps.workflows.insert(&fresh).await {
            Ok(()) => Installed::Created,
            Err(Error::Conflict(_)) => match self.deps.workflows.get(&fresh.id).await? {
                Some(stored) if !stored.enabled => Installed::SwitchedOff,
                _ => Installed::Kept,
            },
            Err(error) => return Err(error),
        };
        Ok(InstalledItem { id: fresh.id, outcome })
    }

    /// Refuse when somebody made something of their own under an id that is
    /// needed: it is not overwritten, and must not be taken for ours.
    async fn check_free(&self, pack: &Pack, agents: &[&AgentDefinition], workflows: &[&PackWorkflow]) -> Result<()> {
        let taken = |what: &str, id: &str| {
            Err(Error::Conflict(format!(
                "there already is {what} '{id}' that somebody made; rename or delete it, then apply the setup again"
            )))
        };
        for agent in agents {
            let stored = self.deps.agents.get(&agent.id).await?;
            if stored.is_some_and(|stored| stored.managed_by != Some(pack.managed_by())) {
                return taken("an agent", &agent.id);
            }
        }
        for workflow in workflows {
            let id = workflow_id(&pack.integration, &workflow.default_key, GLOBAL);
            let stored: Option<WorkflowDefinition> = self.deps.workflows.get(&id).await?;
            if stored.is_some() && state_of(pack, workflow, stored.as_ref()) == DefaultState::Missing {
                return taken("a workflow", &id);
            }
        }
        Ok(())
    }

    /// Every agent, and those of the pack as they would be installed.
    async fn agents_with(&self, pack: &Pack, caller: &Caller) -> Result<Vec<AgentDefinition>> {
        let mut agents = self.deps.agents.list().await?;
        for agent in &pack.agents {
            if !agents.iter().any(|stored| stored.id == agent.id) {
                agents.push(shipped(pack, agent, caller));
            }
        }
        Ok(agents)
    }
}

fn text(need: Need) -> String {
    format!("{}: {}", need.title, need.detail)
}

/// `asked` in the spelling of `known`.
fn known_targets(asked: &[String], known: &[String]) -> Result<Vec<String>> {
    let mut targets = Vec::new();
    for target in asked.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
        let Some(found) = known.iter().find(|k| k.eq_ignore_ascii_case(target)) else {
            return Err(Error::Invalid(format!("carrier has no access to '{target}'")));
        };
        if !targets.contains(found) {
            targets.push(found.clone());
        }
    }
    Ok(targets)
}

fn workflows_of<'a>(pack: &'a Pack, parts: &[&'a Setup]) -> Vec<&'a PackWorkflow> {
    unique(parts.iter().flat_map(|s| &s.workflows)).into_iter().filter_map(|key| pack.workflow(key)).collect()
}

fn rules_of<'a>(parts: &[&'a Setup]) -> Vec<&'a Object> {
    parts.iter().flat_map(|setup| &setup.rules).collect()
}

fn is_used(agent: &AgentDefinition, parts: &[&Setup]) -> bool {
    parts.iter().flat_map(|s| &s.agents).any(|place| place.agent.as_ref() == Some(&agent.id))
}

/// Who works in each place, chosen as the workflows will do it.
fn castings(parts: &[&Setup], agents: &[AgentDefinition], owner_id: Option<&str>) -> Vec<Casting> {
    let mut taken = BTreeSet::new();
    let place = |place: &super::Place| {
        let wanted = Wanted { roles: &place.roles, owner_id };
        let named = |id: &String| agents.iter().find(|agent| agent.id == *id);
        let chosen = choose(agents, wanted, &taken).or_else(|| place.agent.as_ref().and_then(named));
        taken.extend(chosen.map(|agent| agent.id.clone()));
        Casting {
            roles: place.roles.clone(),
            agent_id: chosen.map(|agent| agent.id.clone()),
            shipped: chosen.is_some_and(AgentDefinition::is_shipped),
            passed_over: passed_over(agents, wanted).into_iter().map(|agent| agent.id.clone()).collect(),
        }
    };
    parts.iter().flat_map(|setup| &setup.agents).map(place).collect()
}

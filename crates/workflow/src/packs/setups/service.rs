//! Listing, applying and skipping setups.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::model::{AgentDefinition, Caller, WorkflowDefinition};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::Utc;

use super::casting::{castings, Staffed};
use super::versions;
use super::{
    known_target, Applied, Installed, InstalledItem, Need, NeedStatus, Offer, OptionView, Place, Scope, Selection,
    Setup, SetupView, SetupsView,
};
use crate::definition::{change_stored, Written};
use crate::packs::builtin::{builtin_agents, opened_by};
use crate::packs::{
    awaits_setup, build, default_workflow, privacy, state_of, workflow_id, DefaultState, Integration,
    IntegrationWorkflows, Pack, PackWorkflow, GLOBAL,
};

/// Key-value namespace of "do not suggest the setups of this integration".
const SKIPPED: &str = "integration_setups_skipped";
/// Key-value namespace of answers no workflow stores.
const ANSWERS: &str = "integration_setups_answers";

fn answer_key(integration: &str, option: &str) -> String {
    format!("{integration}:{option}")
}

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

/// The agents `parts` name, as `caller` installs them: those of the pack and the
/// built-in ones.
fn agents_of(pack: &Pack, parts: &[&Setup], caller: &Caller) -> Result<Vec<AgentDefinition>> {
    let shipped = pack.agents.iter().map(|agent| privacy::as_shipped(pack, agent));
    let all = shipped.chain(builtin_agents()?);
    Ok(all.filter(|agent| is_used(agent, parts)).map(|agent| opened_by(&agent, caller)).collect())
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
        let options = self.options(pack, offer).await?;
        let given = given_options(offer, &scope.options, &options, &targets)?;
        let scope = Scope { targets: known_targets(&scope.targets, &targets)?, options: in_effect(&options, &given) };
        let agents = self.agents_with(pack, offer, caller).await?;
        let mut setups = Vec::new();
        for setup in offer.setups.iter() {
            let parts = offer.setups.with_included(std::slice::from_ref(&setup.key))?;
            let mut workflows = Vec::new();
            let (mut staffed, mut outdated) = (Vec::new(), Vec::new());
            for workflow in workflows_of(pack, &parts) {
                let stored = self.deps.workflows.get(&workflow_id(name, &workflow.default_key, GLOBAL)).await?;
                let row = default_workflow(pack, workflow, GLOBAL, stored.as_ref());
                if let Some(stored) = stored.as_ref().filter(|_| row.state != DefaultState::Missing) {
                    outdated.extend(versions::need(pack, offer, &parts, workflow, stored));
                }
                let is_set_up = row.state != DefaultState::Missing && !row.awaits_setup;
                let (steps, owner_id) = match stored.filter(|_| is_set_up) {
                    Some(stored) => (stored.steps, stored.ownership.owner_id),
                    None => (workflow.definition.steps.clone(), owner(caller).map(str::to_owned)),
                };
                staffed.push(Staffed { key: workflow.default_key.clone(), steps, owner_id });
                workflows.push(row);
            }
            let mut needs = offer.support.needs(&unique(parts.iter().flat_map(|s| &s.needs)), &scope).await?;
            let there = workflows.iter().all(|w| w.state != DefaultState::Missing && !w.awaits_setup);
            let installed = there && outdated.is_empty() && offer.support.has_rules(&rules_of(&parts)).await?;
            needs.extend(outdated);
            setups.push(SetupView {
                key: setup.key.clone(),
                name: setup.name.clone(),
                description: setup.description.clone(),
                includes: setup.includes.clone(),
                needs_targets: needs_targets(&parts),
                installed,
                workflows,
                agents: castings(&staffed, &agents),
                options: options_of(&parts, &options),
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
        let known = offer.support.targets().await?;
        let targets = known_targets(&selection.scope.targets, &known)?;
        let rules = rules_of(&parts);
        if targets.is_empty() && needs_targets(&parts) {
            return Err(Error::Invalid("targets is empty: say where the workflows shall work".into()));
        }
        let options = self.options(pack, offer).await?;
        let chosen = given_options(offer, &selection.scope.options, &options, &known)?;
        let scope = Scope { targets, options: in_effect(&options, &chosen) };
        let answered = chosen;
        let chosen = placed(offer, &answered);
        let needs = unique(parts.iter().flat_map(|s| &s.needs));
        let blocking = |need: &Need| need.required && need.status != NeedStatus::Done;
        let workflows = workflows_of(pack, &parts);
        let mut standing = offer.support.needs(&needs, &scope).await?;
        standing.extend(self.outdated(pack, offer, &parts, &workflows).await?);
        let missing: Vec<String> = standing.into_iter().filter(blocking).map(text).collect();
        if !missing.is_empty() {
            return Err(Error::Conflict(format!("not possible yet. {}", missing.join(" "))));
        }
        if !rules.is_empty() {
            offer.support.check_rules(&rules, &scope.targets).await?;
        }
        let agents = agents_of(pack, &parts, caller)?;
        self.check_free(pack, &agents, &workflows).await?;

        let mut applied = Applied { setups: parts.iter().map(|s| s.key.clone()).collect(), ..Applied::default() };
        for agent in agents {
            let outcome = match self.deps.agents.insert(&agent).await {
                Ok(()) => Installed::Created,
                Err(Error::Conflict(_)) => Installed::Kept,
                Err(error) => return Err(error),
            };
            applied.agents.push(InstalledItem { id: agent.id, outcome });
        }
        for workflow in workflows {
            applied.workflows.push(self.install((pack, offer, &parts), workflow, &chosen, caller).await?);
        }
        self.remember(name, &parts, &answered).await?;
        // Last: they start the workflows.
        if !rules.is_empty() {
            applied.rules = offer.support.install_rules(&rules, &scope.targets, actor(caller)).await?;
        }
        if selection.propose_changes {
            applied.proposals = offer.support.propose(&needs, &scope).await?;
        }
        let open = |need: &Need| need.status != NeedStatus::Done;
        applied.open_needs = offer.support.needs(&needs, &scope).await?.into_iter().filter(open).collect();
        self.skip_setups(caller, name, false).await?;
        tracing::info!(integration = name, setups = ?applied.setups, by = actor(caller), "setups were applied");
        Ok(applied)
    }

    /// The needs of `parts` that are about installed workflows.
    async fn outdated(
        &self,
        pack: &Pack,
        offer: &Offer,
        parts: &[&Setup],
        workflows: &[&PackWorkflow],
    ) -> Result<Vec<Need>> {
        let mut needs = Vec::new();
        for workflow in workflows {
            let id = workflow_id(&pack.integration, &workflow.default_key, GLOBAL);
            let stored = self.deps.workflows.get(&id).await?;
            if state_of(pack, workflow, stored.as_ref()) != DefaultState::Missing {
                needs.extend(stored.and_then(|stored| versions::need(pack, offer, parts, workflow, &stored)));
            }
        }
        Ok(needs)
    }

    /// Of a workflow that is there only the fields of `chosen` are touched,
    /// unless it is an earlier version as it was shipped that need not stay (see
    /// [`versions::is_kept`]), or nobody set it up yet: that one becomes what
    /// would be created now.
    async fn install(
        &self,
        (pack, offer, parts): (&Pack, &Offer, &[&Setup]),
        workflow: &PackWorkflow,
        chosen: &[(&Place, &Value)],
        caller: &Caller,
    ) -> Result<InstalledItem> {
        let choose = |definition: &mut WorkflowDefinition| {
            let ours = chosen.iter().filter(|(place, _)| place.workflow == workflow.default_key);
            ours.fold(false, |changed, (place, value)| place.write(definition, value) || changed)
        };
        let mut fresh = build(pack, workflow, GLOBAL, None);
        fresh.ownership.owner_id = owner(caller).map(str::to_owned);
        fresh.ownership.owner_name = caller.subject().and_then(|subject| subject.name.clone());
        choose(&mut fresh);
        let outcome = match self.deps.workflows.insert(&fresh).await {
            Ok(()) => {
                self.open_agents(pack, &fresh).await?;
                Installed::Created
            }
            Err(Error::Conflict(_)) => {
                let update = |stored: Option<&WorkflowDefinition>| {
                    let stored = stored?;
                    if awaits_setup(pack, workflow, stored) {
                        return Some(WorkflowDefinition { created_at: stored.created_at, ..fresh.clone() });
                    }
                    let current = versions::refreshed(pack, offer, workflow, stored)
                        .filter(|_| !versions::is_kept(parts, workflow, stored));
                    let is_newer = current.is_some();
                    let mut new = current.unwrap_or_else(|| stored.clone());
                    new.updated_at = Utc::now();
                    (choose(&mut new) || is_newer).then_some(new)
                };
                let written = change_stored(&*self.deps.workflows, &fresh.id, update).await?;
                let stored = self.deps.workflows.get(&fresh.id).await?;
                if let Some(stored) = &stored {
                    self.open_agents(pack, stored).await?;
                }
                match stored {
                    Some(stored) if !stored.enabled => Installed::SwitchedOff,
                    _ if written == Written::Replaced => Installed::Updated,
                    _ => Installed::Kept,
                }
            }
            Err(error) => return Err(error),
        };
        Ok(InstalledItem { id: fresh.id, outcome })
    }

    /// Refuse when somebody made something of their own under an id that is
    /// needed: it is not overwritten, and must not be taken for ours.
    async fn check_free(&self, pack: &Pack, agents: &[AgentDefinition], workflows: &[&PackWorkflow]) -> Result<()> {
        let taken = |what: &str, id: &str| {
            Err(Error::Conflict(format!(
                "there already is {what} '{id}' that somebody made; rename or delete it, then apply the setup again"
            )))
        };
        for agent in agents {
            let stored = self.deps.agents.get(&agent.id).await?;
            if stored.is_some_and(|stored| stored.managed_by != agent.managed_by || stored.builtin != agent.builtin) {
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

    /// Every option of the offer and how it stands.
    async fn options(&self, pack: &Pack, offer: &Offer) -> Result<Vec<OptionView>> {
        let mut stored = BTreeMap::new();
        let mut options = Vec::new();
        for option in offer.setups.options() {
            let default = option.default_in(pack).unwrap_or_default();
            let mut value = default.clone();
            if let Some(place) = &option.sets {
                if !stored.contains_key(&place.workflow) {
                    let id = workflow_id(&pack.integration, &place.workflow, GLOBAL);
                    let there = self.deps.workflows.get(&id).await?;
                    // Nobody chose what one that waits to be set up has.
                    let is_waiting = |w: &WorkflowDefinition| {
                        pack.workflow(&place.workflow).is_some_and(|shipped| awaits_setup(pack, shipped, w))
                    };
                    stored.insert(&place.workflow, there.filter(|w| !is_waiting(w)));
                }
                if let Some(Some(workflow)) = stored.get(&place.workflow) {
                    value = place.read(&workflow.steps).unwrap_or_default();
                }
            } else if let Some(answer) =
                self.deps.values.get(ANSWERS, &answer_key(&pack.integration, &option.key)).await?
            {
                // An earlier version may have had other choices.
                value = option.checked(&answer, &[]).unwrap_or(value);
            }
            options.push(OptionView { option: option.clone(), default, value });
        }
        Ok(options)
    }

    /// Remember what `given` answers for `parts` and no workflow stores.
    async fn remember(&self, integration: &str, parts: &[&Setup], given: &Object) -> Result<()> {
        for option in parts.iter().flat_map(|setup| &setup.options).filter(|option| option.sets.is_none()) {
            let key = answer_key(integration, &option.key);
            match given.get(&option.key) {
                None => {}
                Some(answer) if *answer == "" => drop(self.deps.values.delete(ANSWERS, &key).await?),
                Some(answer) => self.deps.values.set(ANSWERS, &key, answer.clone(), None).await?,
            }
        }
        Ok(())
    }

    /// Every agent, and those of the offer as they would be installed.
    async fn agents_with(&self, pack: &Pack, offer: &Offer, caller: &Caller) -> Result<Vec<AgentDefinition>> {
        let mut agents = self.deps.agents.list().await?;
        let mut offered = agents_of(pack, &offer.setups.iter().collect::<Vec<_>>(), caller)?;
        offered.retain(|agent| !agents.iter().any(|stored| stored.id == agent.id));
        agents.extend(offered);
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
        let found = known_target(target, known)?;
        if !targets.contains(&found) {
            targets.push(found);
        }
    }
    Ok(targets)
}

/// What of `asked` was answered, checked. An answer that is what stands already
/// is no change, even if it would not be accepted any more.
fn given_options(offer: &Offer, asked: &Object, options: &[OptionView], targets: &[String]) -> Result<Object> {
    let mut given = Object::new();
    for (key, value) in asked.iter().filter(|(_, value)| !value.is_null()) {
        let Some(view) = options.iter().find(|view| view.option.key == *key) else {
            let known: Vec<&str> = offer.setups.options().into_iter().map(|option| option.key.as_str()).collect();
            return Err(Error::Invalid(format!("unknown option '{key}'; use {}", known.join(", "))));
        };
        if *value == view.value {
            continue;
        }
        if view.option.sets.is_some() && view.value.is_null() {
            let why = "its step was removed from the workflow; change the workflow itself, or reset it";
            return Err(Error::Conflict(format!("\"{}\": {why}", view.option.name)));
        }
        given.insert(key.clone(), view.option.checked(value, targets)?);
    }
    Ok(given)
}

/// `given`, and what stands of the other options.
fn in_effect(options: &[OptionView], given: &Object) -> Object {
    let standing = options.iter().filter(|view| !view.value.is_null());
    let mut all: Object = standing.map(|view| (view.option.key.clone(), view.value.clone())).collect();
    all.extend(given.clone());
    all
}

/// Where the workflows have the options of `given`.
fn placed<'a>(offer: &'a Offer, given: &'a Object) -> Vec<(&'a Place, &'a Value)> {
    let options = offer.setups.options().into_iter();
    options.filter_map(|option| Some((option.sets.as_ref()?, given.get(&option.key)?))).collect()
}

fn options_of(parts: &[&Setup], options: &[OptionView]) -> Vec<OptionView> {
    // In the order of the setup, also when another one declares some of them, too.
    let mut views: Vec<OptionView> = Vec::new();
    for option in parts.iter().flat_map(|setup| &setup.options) {
        if !views.iter().any(|view| view.option.key == option.key) {
            views.extend(options.iter().find(|view| view.option.key == option.key).cloned());
        }
    }
    views
}

fn workflows_of<'a>(pack: &'a Pack, parts: &[&'a Setup]) -> Vec<&'a PackWorkflow> {
    unique(parts.iter().flat_map(|s| &s.workflows)).into_iter().filter_map(|key| pack.workflow(key)).collect()
}

/// Whether somebody has to say where the workflows work. Those without a rule,
/// such as scheduled ones, find their work themselves.
fn needs_targets(parts: &[&Setup]) -> bool {
    !rules_of(parts).is_empty()
}

fn rules_of<'a>(parts: &[&'a Setup]) -> Vec<&'a Object> {
    parts.iter().flat_map(|setup| &setup.rules).collect()
}

fn is_used(agent: &AgentDefinition, parts: &[&Setup]) -> bool {
    parts.iter().flat_map(|s| &s.agents).any(|id| *id == agent.id)
}

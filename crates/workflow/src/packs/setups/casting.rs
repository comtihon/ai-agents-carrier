//! Who works in the workflows of a setup, chosen as their steps will do it.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::model::AgentDefinition;
use carrier_core::selection::{fill, passed_over, role_names, Place, Wanted};
use carrier_core::step::Step;
use serde::Deserialize;

use super::{Casting, WorkPlace};

/// The part of a `dynamic` step that says who works there.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Team {
    agent_pool: Vec<Entry>,
    independent_of: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Entry {
    agent_id: String,
    #[serde(deserialize_with = "role_names")]
    role: Vec<String>,
    optional: bool,
    when: Option<String>,
    categories: Vec<String>,
}

impl Entry {
    fn only_checks(&self) -> bool {
        self.categories.len() == 1 && self.categories[0] == "validation"
    }
}

/// A workflow as it is installed, or as it would be.
pub(super) struct Staffed {
    pub key: String,
    pub steps: Vec<Step>,
    pub owner_id: Option<String>,
}

impl Staffed {
    fn castings(&self, agents: &[AgentDefinition]) -> Vec<Casting> {
        let teams = self.steps.iter().filter(|step| step.kind == "dynamic");
        // One that cannot be read does not run either.
        let mut teams: Vec<(usize, &str, Team)> =
            teams.enumerate().filter_map(|(at, step)| Some((at, step.id.as_str(), step.parse().ok()?))).collect();
        // The others first: who works there decides who is independent.
        teams.sort_by_key(|(at, _, team)| (!team.independent_of.is_empty(), *at));
        let mut workers: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        let mut found = Vec::new();
        for (at, step, team) in &teams {
            let (named, open): (Vec<&Entry>, Vec<&Entry>) = team.agent_pool.iter().partition(|e| e.role.is_empty());
            let others = team.independent_of.iter().filter_map(|id| workers.get(id.as_str())).flatten();
            let taken = named.iter().map(|entry| &entry.agent_id).chain(others).cloned().collect();
            let places: Vec<Place<'_>> = open
                .iter()
                .map(|entry| Place {
                    roles: &entry.role,
                    fallback: Some(entry.agent_id.as_str()).filter(|id| !id.is_empty()),
                    closed: false,
                })
                .collect();
            let filled = fill(agents, &places, self.owner_id.as_deref(), taken);
            let mut working: BTreeSet<String> =
                named.iter().filter(|entry| !entry.only_checks()).map(|entry| entry.agent_id.clone()).collect();
            for (entry, agent) in open.iter().zip(filled) {
                let agent = agent.ok();
                working.extend(agent.filter(|_| !entry.only_checks()).map(|agent| agent.id.clone()));
                let wanted = Wanted { roles: &entry.role, owner_id: self.owner_id.as_deref() };
                let casting = Casting {
                    roles: entry.role.clone(),
                    agent_id: agent.map(|agent| agent.id.clone()),
                    shipped: agent.is_some_and(AgentDefinition::is_shipped),
                    passed_over: passed_over(agents, wanted).into_iter().map(|agent| agent.id.clone()).collect(),
                    optional: entry.optional,
                    conditional: entry.when.is_some(),
                    steps: vec![WorkPlace { workflow: self.key.clone(), step: (*step).to_owned() }],
                };
                found.push((*at, casting));
            }
            workers.insert(step, working);
        }
        found.sort_by_key(|(at, _)| *at);
        found.into_iter().map(|(_, casting)| casting).collect()
    }
}

/// One row for each place; steps that ask alike and get the same share one.
pub(super) fn castings(workflows: &[Staffed], agents: &[AgentDefinition]) -> Vec<Casting> {
    let mut rows: Vec<Casting> = Vec::new();
    for casting in workflows.iter().flat_map(|workflow| workflow.castings(agents)) {
        let alike = |row: &&mut Casting| Casting { steps: casting.steps.clone(), ..(**row).clone() } == casting;
        match rows.iter_mut().find(alike) {
            Some(row) => row.steps.extend(casting.steps),
            None => rows.push(casting),
        }
    }
    rows
}

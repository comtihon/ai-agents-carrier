//! Which agent takes each place in the pool.
//!
//! An entry of `agent_pool` either names an agent or asks for a `role`; then
//! [`carrier_core::selection`] decides. The choice is made once per plan and
//! kept in its record: an agent made while the plan runs must not take over
//! in the middle of it.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::model::AgentDefinition;
use carrier_core::selection::{fill, Place, Vacant};
use carrier_core::Object;

use crate::checks::list;
use crate::config::DynamicConfig;

/// Place → agent. An empty agent: nobody takes it.
pub(crate) type Cast = BTreeMap<String, String>;

impl DynamicConfig {
    pub(crate) fn asks_for_roles(&self) -> bool {
        self.agent_pool.iter().any(|entry| !entry.role.is_empty())
    }

    /// Whether `cast` has everybody the step cannot do without.
    pub(crate) fn is_complete(&self, cast: &Cast) -> bool {
        let there = |id: &String| cast.get(id).is_some_and(|agent| !agent.is_empty());
        self.agent_pool.iter().all(|entry| entry.role.is_empty() || entry.optional || there(&entry.agent_id))
    }

    /// Find an agent for every place that asks for a role, none of `excluded`.
    /// Also returns why one the step cannot do without stays empty.
    pub(crate) fn cast(
        &self,
        agents: &[AgentDefinition],
        owner_id: Option<&str>,
        excluded: &BTreeSet<String>,
        state: &Object,
    ) -> (Cast, Option<String>) {
        let named = self.agent_pool.iter().filter(|entry| entry.role.is_empty()).map(|entry| &entry.agent_id);
        let taken = named.chain(excluded).cloned().collect();
        let open: Vec<_> = self.agent_pool.iter().filter(|entry| !entry.role.is_empty()).collect();
        let places: Vec<Place<'_>> = open
            .iter()
            .map(|entry| Place {
                roles: &entry.role,
                fallback: entry.fallback.as_deref(),
                closed: entry.is_closed(state),
            })
            .collect();
        let (mut cast, mut problem) = (Cast::new(), None);
        for (entry, filled) in open.iter().zip(fill(agents, &places, owner_id, taken)) {
            let missing = match &filled {
                Err(Vacant::Fallback(id)) => format!(
                    "agent '{id}' is gone, or others than the workflow's owner may change it: apply the setup again, \
                     or give another agent one of the roles {}",
                    list(&entry.role)
                ),
                _ => format!(
                    "no agent has one of the roles {}: give the role to an agent, or name one in agent_pool",
                    list(&entry.role)
                ),
            };
            if filled.is_err() && !entry.optional {
                problem.get_or_insert(missing);
            }
            cast.insert(entry.agent_id.clone(), filled.map(|agent| agent.id.clone()).unwrap_or_default());
        }
        (cast, problem)
    }

    /// Put the agents of `cast` into the pool and the plan. Places nobody
    /// takes are left out; a job that would ask such a helper keeps an empty
    /// one, so that it is told instead of waiting.
    pub(crate) fn assign(&mut self, cast: &Cast) {
        self.agent_pool.retain(|entry| cast.get(&entry.agent_id).is_none_or(|agent| !agent.is_empty()));
        let put = |id: &mut String| {
            if let Some(agent) = cast.get(id) {
                id.clone_from(agent);
            }
        };
        self.agent_pool.iter_mut().for_each(|entry| put(&mut entry.agent_id));
        for job in self.plan.iter_mut().flatten() {
            put(&mut job.agent_id);
            job.helper.iter_mut().for_each(put);
        }
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn config(pool: carrier_core::Value) -> DynamicConfig {
        let step = json!({"id": "s", "type": "dynamic", "default_agent": false, "agent_pool": pool});
        DynamicConfig::of(&serde_json::from_value(step).unwrap()).unwrap()
    }

    fn agents(all: carrier_core::Value) -> Vec<AgentDefinition> {
        serde_json::from_value(all).unwrap()
    }

    #[test]
    fn nobody_takes_two_places() {
        let config = config(json!([
            {"agent_id": "named"}, {"agent_id": "c", "role": "coder"}, {"agent_id": "r", "role": ["reviewer", "tester"]},
        ]));
        let both = json!(["coder", "reviewer"]);
        let cast = |all| config.cast(&agents(all), None, &BTreeSet::new(), &Object::new()).0;
        let found = cast(json!([{"id": "named", "roles": both}, {"id": "x", "roles": both}, {"id": "r"}]));
        assert_eq!(found, Cast::from([("c".into(), "x".into()), ("r".into(), "r".into())]));
        let found = cast(json!([{"id": "x", "roles": both}, {"id": "y", "roles": ["tester"]}]));
        assert_eq!(found["r"], "y");
    }

    #[test]
    fn a_place_opens_only_when_its_condition_holds() {
        let config = config(json!([
            {"agent_id": "r", "role": "reviewer"},
            {"role": "researcher", "optional": true, "when": "look['private'] == True"},
        ]));
        // The library would come first by its id.
        let both = json!([{"id": "library", "roles": ["reviewer", "researcher"]}, {"id": "strict", "roles": ["reviewer"]},
                          {"id": "tickets", "roles": ["researcher"]}]);
        for (state, reviewer, researcher) in [
            (json!({"look": {"private": true}}), "library", "tickets"),
            (json!({"look": {"private": false}}), "strict", ""),
            (json!({"look": {"private": "true"}}), "strict", ""),
            (json!({"look": {}}), "strict", ""),
            (json!({}), "strict", ""),
        ] {
            let cast = config.cast(&agents(both.clone()), None, &BTreeSet::new(), state.as_object().unwrap()).0;
            assert_eq!((cast["r"].as_str(), cast["researcher"].as_str()), (reviewer, researcher), "{state}");
        }
    }

    #[test]
    fn a_condition_is_for_an_optional_place_and_checked_on_save() {
        for entry in [json!({"role": "x", "when": "a"}), json!({"role": "x", "optional": true, "when": "a =="})] {
            let step = json!({"id": "s", "type": "dynamic", "agent_pool": [entry]});
            let refused = DynamicConfig::of(&serde_json::from_value(step).unwrap()).unwrap_err();
            assert!(refused.to_string().contains("when"), "{refused}");
        }
    }

    #[test]
    fn an_empty_place_is_an_error_unless_it_may_be_empty() {
        let missing = config(json!([{"role": "coder"}])).cast(&[], None, &BTreeSet::new(), &Object::new()).1.unwrap();
        assert!(missing.contains("no agent has one of the roles ['coder']"), "{missing}");
        let mut config = config(json!([{"agent_id": "a"}, {"role": "researcher", "optional": true}]));
        let (cast, problem) = config.cast(&[], None, &BTreeSet::new(), &Object::new());
        assert!(problem.is_none() && config.is_complete(&cast));
        assert_eq!(cast, Cast::from([("researcher".into(), String::new())]));
        config.assign(&cast);
        assert_eq!(config.agent_pool.len(), 1);
    }
}

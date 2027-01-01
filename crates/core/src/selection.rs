//! Which agent does the work of a role.
//!
//! The one rule for it: an agent somebody made comes before one an integration
//! shipped, whatever order they were created in. Everything that looks for an
//! agent by role asks [`choose`], so that a setup shows the same agent the
//! step later uses.

use std::collections::BTreeSet;

use serde::{Deserialize, Deserializer};

use crate::model::{AgentDefinition, Visibility};

/// Who looks for an agent, and for what.
#[derive(Debug, Clone, Copy)]
pub struct Wanted<'a> {
    /// The roles that fit, the best one first.
    pub roles: &'a [String],
    /// Owner of the workflow the agent is to work in.
    pub owner_id: Option<&'a str>,
}

/// Whether only people the owner of the workflow trusts decide what the agent
/// does: the owner, or nobody but administrators. One that is public and
/// belongs to nobody can be changed by everybody.
fn is_trusted(agent: &AgentDefinition, owner_id: Option<&str>) -> bool {
    let ownership = &agent.ownership;
    match (ownership.owner_id.as_deref().filter(|id| !id.is_empty()), owner_id) {
        (Some(theirs), Some(owner)) => theirs == owner,
        (Some(_), None) => false,
        (None, Some(_)) => ownership.visibility != Visibility::Public,
        // Without authentication nothing has an owner.
        (None, None) => true,
    }
}

/// How well the agent fits: the best role it has, and whether it declares it
/// or is only called like it.
fn fit(agent: &AgentDefinition, roles: &[String]) -> Option<(usize, bool)> {
    let declared = roles.iter().position(|role| agent.roles.contains(role));
    let named = || roles.iter().position(|role| *role == agent.id);
    declared.map(|role| (role, false)).or_else(|| named().map(|role| (role, true)))
}

/// The agent for `wanted`, none of `taken`: one agent must not check its own
/// work.
///
/// Somebody else's agent is never chosen, public or not: whoever publishes a
/// "reviewer" would otherwise decide what gets approved in other people's
/// workflows. An author can still name it.
///
/// Among those that remain the order is: made by a user before shipped, the
/// better role, a declared role before an id that only sounds like one, the
/// owner's own before nobody's, then the id.
pub fn choose<'a>(
    agents: &'a [AgentDefinition],
    wanted: Wanted<'_>,
    taken: &BTreeSet<String>,
) -> Option<&'a AgentDefinition> {
    let rank = |agent: &'a AgentDefinition| {
        if agent.builtin || taken.contains(&agent.id) || !is_trusted(agent, wanted.owner_id) {
            return None;
        }
        let fit = fit(agent, wanted.roles)?;
        Some(((agent.is_shipped(), fit, agent.ownership.owner_id.is_none(), agent.id.as_str()), agent))
    };
    agents.iter().filter_map(rank).min_by(|(a, _), (b, _)| a.cmp(b)).map(|(_, agent)| agent)
}

/// Whether `agent` may work where a role was asked for: people the owner does
/// not trust cannot change it. What carrier or an integration ships counts,
/// too; nobody can give an agent of their own that mark.
pub fn may_fill(agent: &AgentDefinition, owner_id: Option<&str>) -> bool {
    agent.builtin || agent.is_shipped() || is_trusted(agent, owner_id)
}

/// A place among agents that work together.
#[derive(Debug, Clone, Copy)]
pub struct Place<'a> {
    /// The roles that fit, the best one first.
    pub roles: &'a [String],
    /// Who takes it when nobody else fits.
    pub fallback: Option<&'a str>,
    /// Nobody may take it now.
    pub closed: bool,
}

/// Why nobody took a place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Vacant {
    Nobody,
    /// The fallback is gone, or somebody made another agent of that name.
    Fallback(String),
}

/// Who takes each of `places`, in their order and nobody twice, and none of
/// `taken`.
///
/// A place whose fallback is a built-in agent goes to that one before another
/// shipped agent: what an integration shipped earlier may still be there.
///
/// What an agent for a closed place knows is not wanted there, so it takes no
/// other place either.
pub fn fill<'a>(
    agents: &'a [AgentDefinition],
    places: &[Place<'_>],
    owner_id: Option<&str>,
    mut taken: BTreeSet<String>,
) -> Vec<Result<&'a AgentDefinition, Vacant>> {
    for place in places.iter().filter(|place| place.closed) {
        let shut_out = agents.iter().filter(|agent| fit(agent, place.roles).is_some());
        taken.extend(shut_out.map(|agent| agent.id.clone()));
    }
    let mut take = |place: &Place<'_>| {
        if place.closed {
            return Err(Vacant::Nobody);
        }
        let is_builtin = |agent: &&AgentDefinition| {
            agent.is_configurable() && place.fallback == Some(agent.id.as_str()) && !taken.contains(&agent.id)
        };
        let builtin = agents.iter().find(is_builtin);
        let chosen = choose(agents, Wanted { roles: place.roles, owner_id }, &taken);
        let agent = match chosen.filter(|agent| builtin.is_none() || !agent.is_shipped()).or(builtin) {
            Some(agent) => agent,
            None => {
                let id = place.fallback.filter(|id| !taken.contains(*id)).ok_or(Vacant::Nobody)?;
                let fallback = agents.iter().find(|agent| agent.id == id && may_fill(agent, owner_id));
                fallback.ok_or_else(|| Vacant::Fallback(id.to_owned()))?
            }
        };
        taken.insert(agent.id.clone());
        Ok(agent)
    };
    places.iter().map(&mut take).collect()
}

/// One role or a list of them, as workflows write them.
pub fn role_names<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Names {
        One(String),
        Many(Vec<String>),
    }
    let names = match Option::<Names>::deserialize(d)? {
        None => Vec::new(),
        Some(Names::One(name)) => vec![name],
        Some(Names::Many(names)) => names,
    };
    Ok(names.into_iter().map(|name| name.trim().to_lowercase()).filter(|name| !name.is_empty()).collect())
}

/// Agents people made for one of the roles that [`choose`] leaves out because
/// others may change them, for telling the owner why.
pub fn passed_over<'a>(agents: &'a [AgentDefinition], wanted: Wanted<'_>) -> Vec<&'a AgentDefinition> {
    let left_out = |agent: &&AgentDefinition| {
        !agent.is_shipped() && fit(agent, wanted.roles).is_some() && !is_trusted(agent, wanted.owner_id)
    };
    agents.iter().filter(left_out).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{json, Value};

    fn pick(agents: &[(&str, Value)], roles: &[&str], owner: Option<&str>, taken: &[&str]) -> Option<String> {
        let agents: Vec<AgentDefinition> = agents
            .iter()
            .map(|(id, fields)| {
                let mut agent = fields.clone();
                agent["id"] = json!(id);
                serde_json::from_value(agent).unwrap()
            })
            .collect();
        let roles: Vec<String> = roles.iter().map(|role| (*role).to_owned()).collect();
        let taken = taken.iter().map(|id| (*id).to_owned()).collect();
        choose(&agents, Wanted { roles: &roles, owner_id: owner }, &taken).map(|agent| agent.id.clone())
    }

    fn shipped(owner: Option<&str>) -> (&'static str, Value) {
        ("a-shipped", json!({"roles": ["reviewer"], "managed_by": "integration:github", "owner_id": owner}))
    }

    #[test]
    fn a_shipped_agent_is_the_last_resort() {
        assert_eq!(pick(&[shipped(None)], &["reviewer"], None, &[]).unwrap(), "a-shipped");
        for theirs in [
            ("zed", json!({"roles": ["reviewer"]})),
            // Not even a better role makes the shipped one win.
            ("zed", json!({"roles": ["validator"]})),
            ("validator", json!({})),
        ] {
            let id = theirs.0;
            assert_eq!(pick(&[shipped(None), theirs], &["reviewer", "validator"], None, &[]).unwrap(), id);
        }
        let coder = ("zed", json!({"roles": ["coder"]}));
        assert_eq!(pick(&[shipped(None), coder], &["reviewer"], None, &[]).unwrap(), "a-shipped");
    }

    #[test]
    fn nobody_puts_an_agent_into_other_peoples_workflows() {
        let reviewer = |owner: Value, visibility: &str| {
            ("reviewer", json!({"roles": ["reviewer"], "owner_id": owner, "visibility": visibility}))
        };
        let ours = shipped(Some("ada"));
        for (theirs, chosen) in [
            (reviewer(json!("eve"), "public"), "a-shipped"),
            // Everybody may change it.
            (reviewer(json!(null), "public"), "a-shipped"),
            (reviewer(json!(null), "private"), "reviewer"),
            (reviewer(json!("ada"), "public"), "reviewer"),
        ] {
            assert_eq!(pick(&[theirs.clone(), ours.clone()], &["reviewer"], Some("ada"), &[]).unwrap(), chosen);
        }
        assert_eq!(pick(&[reviewer(json!("eve"), "public")], &["reviewer"], None, &[]), None);
    }

    /// Whoever may write can create an agent under a name that became free.
    #[test]
    fn only_the_shipped_agent_or_a_trusted_one_is_a_fallback() {
        let roles = vec!["reviewer".to_owned()];
        let place = Place { roles: &roles, fallback: Some("github-reviewer"), closed: false };
        let gone = Err(Vacant::Fallback("github-reviewer".into()));
        let found = Ok("github-reviewer".to_owned());
        for (agent, expected) in [
            (json!({"managed_by": "integration:github", "owner_id": "eve"}), &found),
            (json!({"owner_id": "ada"}), &found),
            (json!({"owner_id": "eve", "visibility": "public"}), &gone),
            (json!({"visibility": "public"}), &gone),
            (json!({"id": "other"}), &gone),
        ] {
            let mut fields = json!({"id": "github-reviewer"});
            fields.as_object_mut().unwrap().extend(agent.as_object().unwrap().clone());
            let agents: Vec<AgentDefinition> = vec![serde_json::from_value(fields).unwrap()];
            let filled = fill(&agents, &[place], Some("ada"), BTreeSet::new()).remove(0);
            assert_eq!(filled.map(|agent| agent.id.clone()), *expected, "{agent}");
        }
    }

    #[test]
    fn a_built_in_fallback_comes_before_an_agent_shipped_earlier_and_after_those_of_people() {
        let roles = vec!["coder".to_owned()];
        let shipped = json!({"id": "github-coder", "roles": ["coder"], "managed_by": "integration:github"});
        let builtin =
            json!({"id": "carrier-coder", "roles": ["coder"], "managed_by": "integration:git", "builtin": true});
        let own = json!({"id": "mine", "roles": ["coder"], "owner_id": "ada"});
        let taker = |agents: &[&Value], fallback: &str| {
            let read = |agent: &&Value| serde_json::from_value((*agent).clone()).unwrap();
            let agents: Vec<AgentDefinition> = agents.iter().map(read).collect();
            let place = Place { roles: &roles, fallback: Some(fallback), closed: false };
            fill(&agents, &[place], Some("ada"), BTreeSet::new()).remove(0).map(|agent| agent.id.clone())
        };
        assert_eq!(taker(&[&shipped, &builtin], "carrier-coder").unwrap(), "carrier-coder");
        // What was installed before names the other one, and keeps it.
        assert_eq!(taker(&[&shipped, &builtin], "github-coder").unwrap(), "github-coder");
        assert!(taker(&[&builtin], "github-coder").is_err());
        for fallback in ["carrier-coder", "github-coder"] {
            assert_eq!(taker(&[&shipped, &builtin, &own], fallback).unwrap(), "mine");
        }
    }

    #[test]
    fn the_order_does_not_depend_on_the_storage() {
        let nobodys = json!({"roles": ["reviewer"], "visibility": "private"});
        let mut agents = vec![
            ("d", json!({"roles": ["tester"], "owner_id": "ada"})),
            ("c", nobodys.clone()),
            ("reviewer", json!({"owner_id": "ada"})),
            ("b", json!({"roles": ["reviewer"], "owner_id": "ada"})),
            ("a", nobodys),
            ("carrier-default", json!({"roles": ["reviewer"], "builtin": true})),
        ];
        let mut taken: Vec<String> = Vec::new();
        for expected in ["b", "a", "c", "reviewer", "d"] {
            let ids: Vec<&str> = taken.iter().map(String::as_str).collect();
            let found = pick(&agents, &["reviewer", "tester"], Some("ada"), &ids).unwrap();
            agents.reverse();
            assert_eq!(pick(&agents, &["reviewer", "tester"], Some("ada"), &ids).unwrap(), expected);
            assert_eq!(found, expected);
            taken.push(found);
        }
    }
}

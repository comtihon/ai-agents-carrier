//! Which agent does the work of a role.
//!
//! The one rule for it: an agent somebody made comes before one an integration
//! shipped, whatever order they were created in. Everything that looks for an
//! agent by role asks [`choose`], so that a setup shows the same agent the
//! step later uses.

use std::collections::BTreeSet;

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

/// Whether the agent has one of the roles, as [`choose`] sees it.
pub fn has_role(agent: &AgentDefinition, roles: &[String]) -> bool {
    fit(agent, roles).is_some()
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

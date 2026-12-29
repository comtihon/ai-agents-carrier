//! What is done once with the data of an older carrier, at the first start of
//! this one. Each can be repeated without harm: a mark is set only after it
//! went through, and replicas may do it at the same time.

use std::sync::Arc;

use carrier_core::model::{AgentDefinition, Caller};
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Object, Result};

use super::Services;
use crate::sections::{clean_roles, AgentSettings, ROLE_CHARS};
use carrier_auth::settings::SettingsSection;

const DONE: &str = "upgrades";
const AGENT_MODEL: &str = "agent_model";
const AGENT_ROLES: &str = "agent_roles";
/// Lost races before an agent is left for the next start.
const MAX_RACES: usize = 10;

pub(super) async fn run(services: &Services) {
    let agents = services.store.repository::<AgentDefinition>();
    for name in [AGENT_MODEL, AGENT_ROLES] {
        if let Err(error) = once(services, name, &agents).await {
            tracing::error!(%error, "the upgrade '{name}' did not go through; it is tried again at the next start");
        }
    }
}

async fn once(services: &Services, name: &str, agents: &Arc<dyn Repository<AgentDefinition>>) -> Result<()> {
    let marks = services.store.key_values();
    if marks.get(DONE, name).await?.is_some() {
        return Ok(());
    }
    let changed = match name {
        AGENT_MODEL => unify_models(&**agents).await?,
        _ => list_roles(services, &**agents).await?,
    };
    tracing::info!(changed, "upgrade '{name}' done");
    marks.set(DONE, name, json!({ "changed": changed }), None).await
}

/// See [`AgentDefinition::unify_old_model`]. What a repository defines stays
/// as it is there; carrier reads the older places as well.
async fn unify_models(agents: &dyn Repository<AgentDefinition>) -> Result<usize> {
    let mut changed = 0;
    for agent in agents.list().await?.into_iter().filter(|agent| agent.source.is_none()) {
        let mut races = 0;
        while let Some(mut found) = agents.get_versioned(&agent.id).await? {
            let before = found.item.agent_input.clone();
            found.item.unify_old_model();
            if found.item.agent_input == before {
                break;
            }
            if agents.replace_version(&found.item, &found.version).await? {
                tracing::info!(agent = agent.id, model = found.item.model(), "its model is now in agent_input.model");
                changed += 1;
                break;
            }
            races += 1;
            if races == MAX_RACES {
                return Err(Error::Conflict(format!("agent '{}' is being changed by others", agent.id)));
            }
        }
    }
    Ok(changed)
}

/// The roles agents have already become part of the list.
async fn list_roles(services: &Services, agents: &dyn Repository<AgentDefinition>) -> Result<usize> {
    let mut roles = AgentSettings::default().roles;
    let known = roles.len();
    for agent in agents.list().await? {
        roles.extend(agent.roles.into_iter().filter(|role| role.chars().count() <= ROLE_CHARS));
    }
    let roles = clean_roles(&roles);
    let added = roles.len() - known;
    if added == 0 {
        return Ok(0);
    }
    let change = Object::from_iter([("roles".to_owned(), json!(roles))]);
    match services.settings_desk.save(&Caller::System, AgentSettings::NAME, &change, Some(0)).await {
        // Somebody has set the list meanwhile.
        Ok(_) | Err(Error::Conflict(_)) => Ok(added),
        Err(error) => Err(error),
    }
}

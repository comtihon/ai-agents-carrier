//! What an integration offers to set up, as its pack describes it.

use carrier_core::{Error, Object, Result};
use serde::Deserialize;

use crate::packs::Pack;

/// A selectable piece: workflows, the agents that work in them, the rules that
/// start them and what they need.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    pub key: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Setups listed before this one that come with it.
    #[serde(default)]
    pub includes: Vec<String>,
    /// `default_key` of workflows of the pack.
    #[serde(default)]
    pub workflows: Vec<String>,
    #[serde(default)]
    pub agents: Vec<Place>,
    /// Names of prerequisites; the integration knows what they mean.
    #[serde(default)]
    pub needs: Vec<String>,
    /// What starts the workflows, in the integration's own terms.
    #[serde(default)]
    pub rules: Vec<Object>,
}

/// A place the workflows fill by role.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    /// The shipped agent that takes it when no other does; without one the
    /// place may stay empty.
    #[serde(default)]
    pub agent: Option<String>,
    pub roles: Vec<String>,
}

/// The setups of one integration, in the order they are shown.
#[derive(Debug, Clone)]
pub struct Setups(Vec<Setup>);

impl Setups {
    /// Refuses a list that names anything its pack does not have.
    pub fn parse(text: &str, pack: &Pack) -> Result<Self> {
        let invalid = |what: String| Error::Invalid(format!("setups of {}: {what}", pack.integration));
        let setups: Vec<Setup> = serde_norway::from_str(text).map_err(|e| invalid(e.to_string()))?;
        for (at, setup) in setups.iter().enumerate() {
            let before = |key: &String| setups[..at].iter().any(|s| s.key == *key);
            let unknown = |kind: &str, name: &str| Err(invalid(format!("'{}' names no {kind} '{name}'", setup.key)));
            if before(&setup.key) {
                return Err(invalid(format!("'{}' is there twice", setup.key)));
            }
            if let Some(key) = setup.includes.iter().find(|key| !before(key)) {
                return unknown("earlier setup", key);
            }
            if let Some(key) = setup.workflows.iter().find(|key| pack.workflow(key).is_none()) {
                return unknown("workflow", key);
            }
            let shipped = |id: &&String| pack.agents.iter().any(|agent| agent.id == **id);
            if let Some(id) = setup.agents.iter().filter_map(|p| p.agent.as_ref()).find(|id| !shipped(id)) {
                return unknown("agent", id);
            }
        }
        Ok(Self(setups))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Setup> {
        self.0.iter()
    }

    /// `keys` and what comes with them, each once and in order.
    pub fn with_included(&self, keys: &[String]) -> Result<Vec<&Setup>> {
        if let Some(unknown) = keys.iter().find(|key| !self.0.iter().any(|s| s.key == **key)) {
            let known: Vec<&str> = self.0.iter().map(|s| s.key.as_str()).collect();
            return Err(Error::Invalid(format!("unknown setup '{unknown}'; use {}", known.join(", "))));
        }
        let mut wanted: Vec<&String> = keys.iter().collect();
        // A setup includes only earlier ones.
        for setup in self.0.iter().rev() {
            if wanted.contains(&&setup.key) {
                wanted.extend(&setup.includes);
            }
        }
        Ok(self.0.iter().filter(|setup| wanted.contains(&&setup.key)).collect())
    }
}

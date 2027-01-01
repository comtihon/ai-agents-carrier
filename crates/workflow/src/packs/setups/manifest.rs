//! What an integration offers to set up, as its pack describes it.

use std::collections::BTreeMap;

use carrier_core::{Error, Object, Result};
use serde::Deserialize;

use super::SetupOption;
use crate::packs::{builtin_agents, Pack};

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
    /// The versions it needs at least of them, and of those that included
    /// setups bring, where an earlier one would end its work wrongly.
    #[serde(default)]
    pub at_least: BTreeMap<String, u32>,
    /// Agents of the pack, or built-in ones, its workflows name for places
    /// nobody else takes.
    #[serde(default)]
    pub agents: Vec<String>,
    /// Names of prerequisites; the integration knows what they mean.
    #[serde(default)]
    pub needs: Vec<String>,
    /// What starts the workflows, in the integration's own terms.
    #[serde(default)]
    pub rules: Vec<Object>,
    /// What can be chosen. Setups that share a key mean the same option.
    #[serde(default)]
    pub options: Vec<SetupOption>,
}

/// The setups of one integration, in the order they are shown.
#[derive(Debug, Clone)]
pub struct Setups(Vec<Setup>);

impl Setups {
    /// Refuses a list that names anything its pack does not have.
    pub fn parse(text: &str, pack: &Pack) -> Result<Self> {
        let invalid = |what: String| Error::Invalid(format!("setups of {}: {what}", pack.integration));
        let setups: Vec<Setup> = serde_norway::from_str(text).map_err(|e| invalid(e.to_string()))?;
        let builtin = builtin_agents()?;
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
            let brings = |key: &String| {
                let included = setups[..at].iter().filter(|s| setup.includes.contains(&s.key));
                included.chain([setup]).any(|s| s.workflows.contains(key))
            };
            for (key, least) in &setup.at_least {
                let version = pack.workflow(key).filter(|_| brings(key));
                let version = version.and_then(|workflow| workflow.pack_version.parse::<u32>().ok());
                if version.is_none_or(|version| version < *least) {
                    return unknown("workflow with that version", key);
                }
            }
            let shipped = |id: &&String| pack.agents.iter().chain(&builtin).any(|agent| agent.id == **id);
            if let Some(id) = setup.agents.iter().find(|id| !shipped(id)) {
                return unknown("agent", id);
            }
            for option in &setup.options {
                option.check(pack).map_err(|e| invalid(format!("'{}': {e}", setup.key)))?;
                let mut others = setups[..at].iter().flat_map(|s| &s.options);
                if others.any(|other| other.key == option.key && other != option) {
                    return Err(invalid(format!("'{}' has another option '{}'", setup.key, option.key)));
                }
            }
        }
        Ok(Self(setups))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Setup> {
        self.0.iter()
    }

    /// Every option, each once.
    pub fn options(&self) -> Vec<&SetupOption> {
        let mut options: Vec<&SetupOption> = Vec::new();
        for option in self.0.iter().flat_map(|setup| &setup.options) {
            if !options.iter().any(|known| known.key == option.key) {
                options.push(option);
            }
        }
        options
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

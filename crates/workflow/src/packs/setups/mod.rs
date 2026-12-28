//! Setups: what an integration ships, installed when somebody selects it.
//!
//! The integration describes them as data ([`Setups`]) and does what only it
//! can ([`SetupSupport`]): check prerequisites, install the rules that start
//! the workflows, and propose changes outside carrier. The rest is the same for
//! all: nothing is installed unselected, nothing a user made is changed, and
//! applying a selection again only adds what is missing.

mod casting;
mod manifest;
mod options;
mod service;
mod versions;

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::{Error, Object, Result};
use serde::{Deserialize, Serialize};

pub use manifest::{Setup, Setups};
pub use options::{Choice, OptionKind, OptionView, Place, SettingField, SetupOption};

/// The setups of an integration and who carries them out.
pub struct Offer {
    pub setups: Setups,
    pub support: Arc<dyn SetupSupport>,
}

/// What a selection is about besides the setups.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Scope {
    /// Where the workflows shall work, such as repositories.
    pub targets: Vec<String>,
    /// Answers and choices by the key of a [`SetupOption`]. The integration gets
    /// them with what is stored, or else the default, for those not given.
    pub options: Object,
}

/// `asked` in the spelling of `known`.
fn known_target(asked: &str, known: &[String]) -> Result<String> {
    let asked = asked.trim();
    let found = known.iter().find(|name| name.eq_ignore_ascii_case(asked));
    found.cloned().ok_or_else(|| Error::Invalid(format!("carrier has no access to '{asked}'")))
}

/// Who gets a prerequisite done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NeedStatus {
    Done,
    /// carrier can, once somebody confirms it.
    Carrier,
    /// Only a person can.
    User,
}

/// A file somebody can add by hand.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProposedFile {
    pub path: String,
    pub content: String,
}

/// A prerequisite and how it stands.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Need {
    pub key: String,
    /// The target it is about; `None`: all of them.
    pub target: Option<String>,
    pub title: String,
    pub status: NeedStatus,
    /// Nothing works without it, so nothing is installed before it is done.
    pub required: bool,
    /// What is missing and what to do about it.
    pub detail: String,
    /// Where to do it.
    pub link: Option<String>,
    pub files: Vec<ProposedFile>,
}

/// A change proposed outside carrier, for a person to accept there.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Proposal {
    pub target: String,
    /// `None` when it failed or there was nothing to change.
    pub url: Option<String>,
    pub detail: String,
}

/// What only the integration can do for its setups.
#[async_trait]
pub trait SetupSupport: Send + Sync {
    /// Where workflows can work now.
    async fn targets(&self) -> Result<Vec<String>>;

    /// How the prerequisites `keys` stand. Without targets only what does not
    /// depend on one.
    async fn needs(&self, keys: &[&str], scope: &Scope) -> Result<Vec<Need>>;

    /// Whether every one of `rules` is there.
    async fn has_rules(&self, rules: &[&Object]) -> Result<bool>;

    /// Refuse what [`Self::install_rules`] could not install, and change
    /// nothing.
    async fn check_rules(&self, rules: &[&Object], targets: &[String]) -> Result<()>;

    /// Add what is missing of `rules` for `targets`, after everything that is
    /// there already; the names of rules that were added or extended.
    async fn install_rules(&self, rules: &[&Object], targets: &[String], actor: Option<&str>) -> Result<Vec<String>>;

    /// Propose the changes that get the prerequisites `keys` done. Nothing
    /// changes before a person accepts them.
    async fn propose(&self, keys: &[&str], scope: &Scope) -> Result<Vec<Proposal>>;
}

/// Who works where a workflow asks for a role: an agent people made, or the
/// shipped one.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Casting {
    pub roles: Vec<String>,
    /// Who works there; `None`: nobody, and the workflow does without.
    pub agent_id: Option<String>,
    /// It is the one the integration ships.
    pub shipped: bool,
    /// Fitting agents that are not used because others than the owner of the
    /// workflow may change them.
    pub passed_over: Vec<String>,
    /// The workflow does without when nobody fits. Else a missing agent stops
    /// it, or a person is asked.
    pub optional: bool,
    /// Asked only when the workflow allows it for the case at hand, such as a
    /// private repository.
    pub conditional: bool,
    /// The steps this is about.
    pub steps: Vec<WorkPlace>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkPlace {
    /// `default_key` of the workflow.
    pub workflow: String,
    pub step: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SetupView {
    pub key: String,
    pub name: String,
    pub description: String,
    pub includes: Vec<String>,
    /// Repositories, or whatever the targets are, have to be selected for it.
    pub needs_targets: bool,
    /// Its workflows and the rules that start them are there.
    pub installed: bool,
    pub workflows: Vec<super::DefaultWorkflow>,
    pub agents: Vec<Casting>,
    /// Those of the setups it includes, too.
    pub options: Vec<OptionView>,
    pub needs: Vec<Need>,
}

/// Everything an integration offers and how it stands.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SetupsView {
    pub integration: String,
    pub label: String,
    pub configured: bool,
    /// Somebody chose not to be asked again.
    pub skipped: bool,
    /// Worth suggesting: configured, not skipped, and nothing installed.
    pub suggested: bool,
    pub targets: Vec<String>,
    pub setups: Vec<SetupView>,
}

/// What somebody selected.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Selection {
    pub setups: Vec<String>,
    #[serde(flatten)]
    pub scope: Scope,
    /// The person agreed that carrier proposes the changes it can make outside
    /// (see [`SetupSupport::propose`]).
    pub propose_changes: bool,
}

/// What became of a workflow or an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Installed {
    Created,
    /// There already, and left as it is.
    Kept,
    /// There already, and has the options that were chosen now, was an earlier
    /// version that nobody had changed, or was waiting to be set up.
    Updated,
    /// There already and switched off by somebody: whoever did it switches it on again.
    SwitchedOff,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InstalledItem {
    pub id: String,
    pub outcome: Installed,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Applied {
    pub setups: Vec<String>,
    pub agents: Vec<InstalledItem>,
    pub workflows: Vec<InstalledItem>,
    /// Added or extended.
    pub rules: Vec<String>,
    pub proposals: Vec<Proposal>,
    /// What is still to be done.
    pub open_needs: Vec<Need>,
}

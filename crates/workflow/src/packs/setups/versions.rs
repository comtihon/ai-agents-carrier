//! Installed workflows that are older than what a setup needs.
//!
//! One that nobody changed is replaced when a setup is applied, unless the new
//! version says it has to be asked for and the setup works without it. What people
//! changed is theirs: the setup says so instead of starting something that the
//! older version ends wrongly.

use carrier_core::model::WorkflowDefinition;
use carrier_core::Value;

use super::{Need, NeedStatus, Offer, Place, Setup};
use crate::packs::pack::PackDefinition;
use crate::packs::{build, Pack, PackWorkflow, GLOBAL};

/// 0 for what is no number.
fn number(version: Option<&str>) -> u32 {
    version.and_then(|version| version.parse().ok()).unwrap_or_default()
}

/// The options of a stored workflow that setups set.
fn chosen<'a>(offer: &'a Offer, stored: &WorkflowDefinition, key: &str) -> Vec<(&'a Place, Value)> {
    let places = offer.setups.options().into_iter().filter_map(|option| option.sets.as_ref());
    let places = places.filter(|place| place.workflow == key);
    places.filter_map(|place| Some((place, place.read(&stored.steps).filter(|value| !value.is_null())?))).collect()
}

/// The current version for `stored`, with its options, if `stored` is an
/// earlier one that nobody changed otherwise.
pub(super) fn refreshed(
    pack: &Pack,
    offer: &Offer,
    workflow: &PackWorkflow,
    stored: &WorkflowDefinition,
) -> Option<WorkflowDefinition> {
    let options = chosen(offer, stored, &workflow.default_key);
    let with_options = |workflow: &PackWorkflow| {
        let mut built = build(pack, workflow, GLOBAL, Some(stored));
        for (place, value) in &options {
            place.write(&mut built, value);
        }
        built
    };
    let is_version = |earlier: &&PackWorkflow| {
        earlier.default_key == workflow.default_key && stored.pack_version.as_ref() == Some(&earlier.pack_version)
    };
    // Different texts were shipped under one number.
    let is_unchanged = |earlier: &PackWorkflow| PackDefinition::of(&with_options(earlier)).is_in(stored);
    pack.earlier.iter().filter(is_version).any(is_unchanged).then(|| with_options(workflow))
}

/// The version of `workflow` that `parts` cannot do without.
pub(super) fn least(parts: &[&Setup], workflow: &PackWorkflow) -> Option<u32> {
    parts.iter().filter_map(|setup| setup.at_least.get(&workflow.default_key)).max().copied()
}

/// Whether `stored`, an earlier version, stays although it could be replaced.
pub(super) fn is_kept(parts: &[&Setup], workflow: &PackWorkflow, stored: &WorkflowDefinition) -> bool {
    let is_enough = |least| number(stored.pack_version.as_deref()) >= least;
    workflow.keeps_earlier && least(parts, workflow).is_none_or(is_enough)
}

/// What stands in the way of `parts` when `workflow` is installed as `stored`.
pub(super) fn need(
    pack: &Pack,
    offer: &Offer,
    parts: &[&Setup],
    workflow: &PackWorkflow,
    stored: &WorkflowDefinition,
) -> Option<Need> {
    let least = least(parts, workflow)?;
    if number(stored.pack_version.as_deref()) >= least {
        return None;
    }
    let name = &workflow.definition.name;
    let (status, detail) = if refreshed(pack, offer, workflow, stored).is_some() {
        (NeedStatus::Carrier, format!("carrier updates the installed workflow '{name}' when you apply the setup."))
    } else {
        let why = format!(
            "Somebody changed the installed workflow '{name}', and this setup needs version {least} of it. Note what \
             was changed, reset the workflow, and change it again."
        );
        (NeedStatus::User, why)
    };
    Some(Need {
        key: "workflow".into(),
        target: None,
        title: format!("Workflow {name}"),
        status,
        required: status == NeedStatus::User,
        detail,
        link: None,
        files: Vec::new(),
    })
}

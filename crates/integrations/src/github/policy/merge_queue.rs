//! Which repositories carrier merges updates into by itself.

use carrier_core::{Error, Result};
use serde::{Deserialize, Serialize};

use super::{clean, is_protected, is_repository};
use crate::github::update_type::UpdateType;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueMode {
    #[default]
    Off,
    /// Say what would be merged, and change nothing.
    DryRun,
}

/// The largest update that goes in on green checks alone. A major one, a
/// breaking 0.x one and a new language version always need carrier's approval.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unapproved {
    None,
    Patch,
    #[default]
    Minor,
}

impl Unapproved {
    pub(in crate::github) fn allows(self, size: UpdateType) -> bool {
        match self {
            Self::None => false,
            Self::Patch => size == UpdateType::Patch,
            Self::Minor => size != UpdateType::Major,
        }
    }
}

/// What decides about merging in a repository with its own merge script.
pub(in crate::github) fn deciding_files() -> Vec<String> {
    let files =
        [".github/scripts/*", ".github/workflows/dependabot-merge.yml", ".github/workflows/carrier-approved.yml"];
    files.map(str::to_owned).to_vec()
}

fn staging() -> String {
    "staging".into()
}

fn cloud_build() -> String {
    "google-cloud-build".into()
}

/// A repository with a queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Queued {
    /// `owner/name`, no pattern: a new repository must not get in unnoticed.
    pub repository: String,
    /// Never `main` or `master`.
    #[serde(default = "staging")]
    pub base: String,
    /// The checks that must have succeeded.
    #[serde(deserialize_with = "clean")]
    pub required_checks: Vec<String>,
    /// Slug of the App that reports them.
    #[serde(default = "cloud_build")]
    pub required_app: String,
    #[serde(default)]
    pub without_approval: Unapproved,
    /// Files (globs) that only a person merges a change of. An empty list has
    /// to be written down: no list means [`deciding_files`].
    #[serde(default = "deciding_files")]
    pub person_for: Vec<String>,
}

/// Unlike `auto_merge` it may name a repository's default branch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeQueuePolicy {
    #[serde(default)]
    pub mode: QueueMode,
    #[serde(default)]
    pub repositories: Vec<Queued>,
    /// Dependencies (globs) whose updates need carrier's approval whatever
    /// their size, such as a server that migrates its database for good.
    #[serde(default)]
    pub approval_for: Vec<String>,
}

/// Such as `.github/x`, unlike `/x`, `./x` and `../x`.
fn is_hidden(path: &str) -> bool {
    path.strip_prefix('.').is_some_and(|rest| !rest.starts_with(['/', '.']))
}

/// Whether every pattern says something. One that is empty would look like a
/// restriction and be none.
fn trim(patterns: &mut [String]) -> bool {
    patterns.iter_mut().for_each(|pattern| *pattern = pattern.trim().to_owned());
    patterns.iter().all(|pattern| !pattern.is_empty())
}

impl MergeQueuePolicy {
    pub(super) fn is_unset(&self) -> bool {
        *self == Self::default()
    }

    pub(super) fn normalize(&mut self) -> Result<()> {
        let invalid = |why: String| Err(Error::Invalid(format!("merge_queue: {why}")));
        if !trim(&mut self.approval_for) {
            return invalid("approval_for has an empty name".into());
        }
        let mut seen = Vec::new();
        for queued in &mut self.repositories {
            for field in [&mut queued.repository, &mut queued.base, &mut queued.required_app] {
                *field = field.trim().to_owned();
            }
            let has_files = trim(&mut queued.person_for);
            let name = &queued.repository;
            if !has_files {
                return invalid(format!("person_for of '{name}' has an empty path"));
            }
            // It would match nothing and look like a protection.
            if let Some(path) = queued.person_for.iter().find(|path| path.starts_with(['/', '.']) && !is_hidden(path)) {
                return invalid(format!("person_for of '{name}': '{path}' has to begin at the top, as in 'docs/*'"));
            }
            if !is_repository(name) {
                return invalid(format!("'{name}' is not owner/name"));
            }
            if queued.required_checks.is_empty() || queued.required_app.is_empty() {
                return invalid(format!("'{name}' needs required_checks and the App that reports them"));
            }
            if is_protected(&queued.base) {
                return invalid(format!("merging into '{}' is never allowed", queued.base));
            }
            if queued.base.is_empty() || queued.base.contains(['*', '?', '[']) {
                return invalid(format!("the base branch of '{name}' must be an exact name"));
            }
            let lower = name.to_lowercase();
            if seen.contains(&lower) {
                return invalid(format!("'{name}' is there twice"));
            }
            seen.push(lower);
        }
        Ok(())
    }
}

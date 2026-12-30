//! Which repositories carrier merges updates into by itself.

use carrier_core::{Error, Result};
use serde::{Deserialize, Serialize};

use super::{clean, is_protected, is_repository};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueMode {
    #[default]
    Off,
    /// Say what would be merged, and change nothing.
    DryRun,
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
}

/// Unlike `auto_merge` it may name a repository's default branch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeQueuePolicy {
    #[serde(default)]
    pub mode: QueueMode,
    #[serde(default)]
    pub repositories: Vec<Queued>,
}

impl MergeQueuePolicy {
    pub(super) fn is_unset(&self) -> bool {
        *self == Self::default()
    }

    pub(super) fn normalize(&mut self) -> Result<()> {
        let invalid = |why: String| Err(Error::Invalid(format!("merge_queue: {why}")));
        let mut seen = Vec::new();
        for queued in &mut self.repositories {
            for field in [&mut queued.repository, &mut queued.base, &mut queued.required_app] {
                *field = field.trim().to_owned();
            }
            let name = &queued.repository;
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

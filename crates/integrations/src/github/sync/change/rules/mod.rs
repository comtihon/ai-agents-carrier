//! What a change may do to a file. Everything that is not allowed is refused.
//!
//! No I/O: the caller reads the files. The new content is always compared with
//! what the base branch has, so that everything a commit would put there is
//! looked at, whoever wrote it.

mod actions;
mod versions;
mod yaml;

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

pub(super) use actions::{pins, updates, Dependency};

/// A kind of change that a step may allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::github) enum Kind {
    /// The version of an action or a reusable workflow.
    ActionVersions,
    /// Versions given to actions, in a matrix or in the environment.
    ToolVersions,
    /// The tag of a container image.
    ImageVersions,
    /// The text of `run:` steps.
    Scripts,
}

impl Kind {
    pub const DEFAULT: [Self; 3] = [Self::ActionVersions, Self::ToolVersions, Self::ImageVersions];
}

/// Why a change is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Violation {
    pub path: String,
    /// From 1; `None` when it is about the whole file.
    pub line: Option<usize>,
    pub why: String,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}:{line}: {}", self.path, self.why),
            None => write!(f, "{}: {}", self.path, self.why),
        }
    }
}

/// One file before and after.
pub(super) struct Versions<'a> {
    pub path: &'a str,
    /// On the base branch.
    pub before: &'a str,
    pub after: &'a str,
    /// The only versions that may come into it, if not any.
    pub only: Option<&'a BTreeSet<Dependency>>,
}

/// The rules for a type of file. Another type gets a variant of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RuleSet {
    /// Workflows of GitHub Actions.
    Actions,
}

impl RuleSet {
    /// The rules for the file at `path`; the error says why there are none.
    pub fn of(path: &str) -> Result<Self, String> {
        if actions::covers(path) {
            return Ok(Self::Actions);
        }
        Err(format!("there are no rules for this file: only .yml and .yaml files directly in {} have some", super::DIR))
    }

    /// Every rule that the change breaks. `known` are the [`pins`] in use.
    pub fn check(self, file: &Versions<'_>, allow: &BTreeSet<Kind>, known: &BTreeSet<String>) -> Vec<Violation> {
        match self {
            Self::Actions => actions::check(file, allow, known),
        }
    }
}

#[cfg(test)]
mod tests;

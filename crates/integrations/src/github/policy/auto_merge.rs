//! The guards of merges, and what the checks of a commit say.

use carrier_core::{Error, Result, Value};
use serde::{Deserialize, Serialize};

use super::{clean, contains, update_type_list};
use crate::github::events::GREEN_CONCLUSIONS;
use crate::github::update_type::UpdateType;
use crate::shared::json::{items, text};

/// Never merged into, whatever the policy says; nor is the default branch.
const PROTECTED_BRANCHES: [&str; 2] = ["main", "master"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMethod {
    Merge,
    #[default]
    Squash,
    Rebase,
}

impl MergeMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }
}

fn default_authors() -> Vec<String> {
    vec!["dependabot[bot]".to_owned()]
}

fn default_update_types() -> Vec<UpdateType> {
    vec![UpdateType::Patch, UpdateType::Minor]
}

/// Guards of every merge carrier does. Without base branches nothing is merged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoMergePolicy {
    #[serde(default, deserialize_with = "clean")]
    pub base_branches: Vec<String>,
    #[serde(default = "default_authors", deserialize_with = "clean")]
    pub authors: Vec<String>,
    #[serde(default = "default_update_types", deserialize_with = "update_type_list")]
    pub update_types: Vec<UpdateType>,
    #[serde(default)]
    pub merge_method: MergeMethod,
}

impl Default for AutoMergePolicy {
    fn default() -> Self {
        Self {
            base_branches: Vec::new(),
            authors: default_authors(),
            update_types: default_update_types(),
            merge_method: MergeMethod::default(),
        }
    }
}

/// Carrier writes to no branch with such a name. Where the repository is known,
/// ask `Installation::is_branch_protected`, which knows its default branch.
pub(in crate::github) fn is_protected(branch: &str) -> bool {
    PROTECTED_BRANCHES.contains(&branch.to_lowercase().as_str())
}

impl AutoMergePolicy {
    pub(super) fn validate(&self) -> Result<()> {
        if let Some(branch) = self.base_branches.iter().find(|b| is_protected(b)) {
            return Err(Error::Invalid(format!("auto-merge into '{branch}' is never allowed")));
        }
        if self.base_branches.iter().any(|b| b.contains(['*', '?', '['])) {
            return Err(Error::Invalid("auto-merge base branches must be exact names, not patterns".into()));
        }
        if self.update_types.contains(&UpdateType::Major) {
            return Err(Error::Invalid("auto-merge allows only patch and minor updates, not major".into()));
        }
        Ok(())
    }

    /// Why carrier must not merge this pull request whatever its checks say.
    /// `pr` is the pull request as the REST API reports it now.
    pub fn pull_refusal(&self, pr: &Value) -> Option<String> {
        let base = text(&pr["base"]["ref"]);
        let author = text(&pr["user"]["login"]);
        let default = text(&pr["base"]["repo"]["default_branch"]);
        if pr["state"] != "open" || pr["merged"] == true {
            Some("the pull request is not open".into())
        } else if pr["draft"] == true {
            Some("the pull request is a draft".into())
        } else if is_protected(&base) || base.eq_ignore_ascii_case(&default) {
            Some(format!("merging into '{base}' is never allowed"))
        } else if !contains(&self.base_branches, &base) {
            Some(format!("base branch '{base}' is not in the auto-merge allowlist"))
        } else if default.is_empty() {
            Some("GitHub does not say which branch is the default one".into())
        } else if !contains(&self.authors, &author) {
            Some(format!("author '{author}' is not in the auto-merge allowlist"))
        } else if pr["mergeable"] == false {
            Some("GitHub reports the pull request as not mergeable".into())
        } else {
            None
        }
    }

    /// Why an update of this size is not merged without a workflow.
    pub fn update_refusal(&self, update: UpdateType) -> Option<String> {
        let allowed = update != UpdateType::Major && self.update_types.contains(&update);
        (!allowed).then(|| format!("a {} update is not auto-merged", update.as_str()))
    }
}

/// What the checks of a commit say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checks {
    Green,
    /// Waiting may still turn it green: nothing reported yet, or running.
    Pending(String),
    Red(String),
}

impl Checks {
    /// `runs`: the commit's check runs; `status`: its combined commit status.
    pub fn of(runs: &[Value], status: &Value) -> Self {
        let statuses = status["total_count"].as_u64().filter(|n| *n > 0);
        let statuses = statuses.unwrap_or(items(&status["statuses"]).len() as u64);
        if runs.is_empty() && statuses == 0 {
            return Self::Pending("no checks reported for the head commit".into());
        }
        let mut pending = None;
        for run in runs {
            let name = run["name"].as_str().unwrap_or("?");
            let conclusion = run["conclusion"].as_str().unwrap_or("None");
            if run["status"] != "completed" {
                let state = run["status"].as_str().unwrap_or("pending");
                pending.get_or_insert(format!("check '{name}' is still {state}"));
            } else if !GREEN_CONCLUSIONS.contains(&conclusion) {
                return Self::Red(format!("check '{name}' concluded {conclusion}"));
            }
        }
        if statuses > 0 {
            match status["state"].as_str().unwrap_or("None") {
                "success" => {}
                state @ ("failure" | "error") => return Self::Red(format!("commit status is {state}")),
                state => {
                    pending.get_or_insert(format!("commit status is {state}"));
                }
            }
        }
        pending.map_or(Self::Green, Self::Pending)
    }

    /// Why the checks are not green.
    pub fn refusal(self) -> Option<String> {
        match self {
            Self::Green => None,
            Self::Pending(why) | Self::Red(why) => Some(why),
        }
    }
}

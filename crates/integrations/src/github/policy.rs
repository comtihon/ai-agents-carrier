//! Routing policy of the GitHub integration: rules and the merge guards.
//!
//! Stored from the UI (`integrations` / `github_policy`), independent of where
//! the App credentials come from. Rules are tried in order and the first
//! enabled one that matches decides, with one exception: a
//! `wait_for_all_checks` rule whose conclusions no check has leaves the event
//! to the next matching rule (see [`super::gate`]).

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::ports::glob_match;
use carrier_core::{Error, Result, Value};
use serde::{Deserialize, Deserializer, Serialize};

use super::events::{EventKind, GitHubEvent, GREEN_CONCLUSIONS};
use super::update_type::UpdateType;
use crate::shared::json::{items, string_list, text};

/// Never merged into, whatever the policy says.
const PROTECTED_BRANCHES: [&str; 2] = ["main", "master"];

fn clean<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    Value::deserialize(deserializer).map(|value| string_list(&value))
}

fn event_kinds<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<EventKind>, D::Error> {
    let parse = |name: String| {
        EventKind::parse(&name).ok_or_else(|| {
            let known: Vec<_> = EventKind::ALL.iter().map(|k| k.as_str()).collect();
            serde::de::Error::custom(format!("unknown event '{name}'; use one of {}", known.join(", ")))
        })
    };
    clean(deserializer)?.into_iter().map(parse).collect()
}

fn update_type_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<UpdateType>, D::Error> {
    let parse = |name: String| {
        UpdateType::parse(&name).ok_or_else(|| serde::de::Error::custom(format!("unknown update type '{name}'")))
    };
    clean(deserializer)?.into_iter().map(parse).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Workflow,
    AutoMerge,
}

/// How often a rule may start its workflow for the same thing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Dedupe {
    /// Once per target and commit within `dedup_window_seconds`.
    #[default]
    #[serde(rename = "")]
    Window,
    /// Once ever per workflow, pull request and head commit.
    #[serde(rename = "pr_head")]
    PrHead,
}

fn yes() -> bool {
    true
}

/// One routing rule. An empty filter matches anything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default, deserialize_with = "event_kinds")]
    pub events: Vec<EventKind>,
    /// The delivery's action: `opened`, `completed`, …
    #[serde(default, deserialize_with = "clean")]
    pub actions: Vec<String>,
    /// `owner/name`, globs allowed.
    #[serde(default, deserialize_with = "clean")]
    pub repos: Vec<String>,
    /// A pull request's base branch, else the event's branch; globs allowed.
    #[serde(default, deserialize_with = "clean")]
    pub branches: Vec<String>,
    #[serde(default, deserialize_with = "clean")]
    pub conclusions: Vec<String>,
    #[serde(default, deserialize_with = "clean")]
    pub authors: Vec<String>,
    #[serde(default, deserialize_with = "clean")]
    pub labels: Vec<String>,
    /// None of these may be on the pull request or issue (`needs_human`).
    #[serde(default, deserialize_with = "clean")]
    pub exclude_labels: Vec<String>,
    #[serde(default, deserialize_with = "update_type_list")]
    pub update_types: Vec<UpdateType>,
    /// `true`: only events about a pull request; `false`: none of them.
    #[serde(default)]
    pub pull_request: Option<bool>,
    /// Match `issues` / `issue_comment` events of pull request conversations.
    #[serde(default)]
    pub on_pull_requests: bool,
    pub action: RuleAction,
    #[serde(default)]
    pub workflow_id: String,
    #[serde(default)]
    pub dedup_window_seconds: Option<i64>,
    #[serde(default)]
    pub dedupe: Dedupe,
    /// Start only when every check of the head commit is done; `conclusions`
    /// then applies to all of them together.
    #[serde(default)]
    pub wait_for_all_checks: bool,
    /// App slugs whose checks are not waited for; carrier's own always.
    #[serde(default, deserialize_with = "clean")]
    pub wait_exclude_checks: Vec<String>,
    /// Leave out pull requests from forks: anybody can open one.
    #[serde(default, skip_serializing_if = "is_off")]
    pub skip_forks: bool,
    #[serde(default, skip_serializing_if = "is_off")]
    pub skip_drafts: bool,
    /// Of a waiting rule: start, too, when the pull request conflicts with its
    /// base branch, whatever its checks say. No event tells about that, so
    /// `github.wait_checks` looks for it.
    #[serde(default, skip_serializing_if = "is_off")]
    pub on_conflict: bool,
    /// Start again when the pull request got a conflict after its run
    /// completed, which `on_conflict` does not see: that is for a head without
    /// a run. `github.reconcile` looks for it.
    #[serde(default, skip_serializing_if = "is_off")]
    pub restart_on_conflict: bool,
    /// Labels of `exclude_labels` that do not keep such a pull request away:
    /// what the workflow approved can no longer be merged.
    #[serde(default, deserialize_with = "clean", skip_serializing_if = "Vec::is_empty")]
    pub restart_ignores_labels: Vec<String>,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a reference
fn is_off(option: &bool) -> bool {
    !option
}

fn contains(list: &[String], value: &str) -> bool {
    list.iter().any(|item| item.to_lowercase() == value.to_lowercase())
}

fn any_glob(patterns: &[String], value: &str) -> bool {
    patterns.iter().any(|p| glob_match(&p.to_lowercase(), &value.to_lowercase()))
}

impl Rule {
    fn normalize(&mut self) -> Result<()> {
        self.name = self.name.trim().to_owned();
        self.workflow_id = self.workflow_id.trim().to_owned();
        if self.name.is_empty() {
            return Err(Error::Invalid("a rule needs a name".into()));
        }
        let invalid = |problem: &str| Err(Error::Invalid(format!("rule '{}': {problem}", self.name)));
        let workflow = self.action == RuleAction::Workflow;
        if workflow && self.workflow_id.is_empty() {
            return invalid("action workflow needs a workflow_id");
        }
        if !workflow && (self.wait_for_all_checks || self.dedupe != Dedupe::Window) {
            return invalid("dedupe / wait_for_all_checks apply only to action: workflow");
        }
        if self.dedupe == Dedupe::PrHead && !self.targets_pull_requests() {
            return invalid(
                "dedupe: pr_head needs a rule that targets pull requests (pull_request: true, or events limited to \
                 check_run / pull_request)",
            );
        }
        if self.wait_for_all_checks && self.dedupe != Dedupe::PrHead {
            return invalid(
                "wait_for_all_checks requires dedupe: pr_head (permanent dedup is needed to prevent repeated runs \
                 per commit)",
            );
        }
        if self.on_conflict && !self.wait_for_all_checks {
            return invalid("on_conflict requires wait_for_all_checks");
        }
        if self.restart_on_conflict && self.dedupe != Dedupe::PrHead {
            return invalid("restart_on_conflict requires dedupe: pr_head (it counts the runs per commit)");
        }
        if !self.restart_on_conflict && !self.restart_ignores_labels.is_empty() {
            return invalid("restart_ignores_labels applies only with restart_on_conflict: true");
        }
        if let Some(label) = self.restart_ignores_labels.iter().find(|l| !contains(&self.exclude_labels, l)) {
            return invalid(&format!("restart_ignores_labels: '{label}' is not in exclude_labels"));
        }
        Ok(())
    }

    fn targets_pull_requests(&self) -> bool {
        let about_prs = |kind: &EventKind| matches!(kind, EventKind::CheckRun | EventKind::PullRequest);
        self.pull_request == Some(true) || (!self.events.is_empty() && self.events.iter().all(about_prs))
    }

    /// Whether events of `repository` concern the rule.
    pub(super) fn is_for(&self, repository: &str) -> bool {
        self.repos.is_empty() || any_glob(&self.repos, repository)
    }

    /// Whether the rule waits for every check before it starts its workflow.
    pub fn is_wait_rule(&self) -> bool {
        self.enabled && self.wait_for_all_checks && self.action == RuleAction::Workflow
    }

    pub fn matches(&self, event: &GitHubEvent) -> bool {
        // Of a waiting rule, `conclusions` applies to all checks of the commit,
        // which only the gate knows: the last one to finish may be `skipped`.
        let conclusions = self.wait_for_all_checks || self.allows_conclusion(&event.conclusion);
        let update_type = event.update_type.unwrap_or(UpdateType::Major);
        let update_types =
            self.update_types.is_empty() || (event.pr_number.is_some() && self.update_types.contains(&update_type));
        conclusions && update_types && self.could_match(event)
    }

    /// [`Self::matches`] without the filters a listed pull request cannot
    /// answer yet (update type, conclusions). `false` means it costs no API
    /// call on this rule's behalf.
    pub fn could_match(&self, event: &GitHubEvent) -> bool {
        let is_pr = event.pr_number.is_some();
        let has_author = is_pr || event.event.is_issue();
        let labelled = |wanted: &[String]| wanted.iter().any(|label| contains(&event.labels, label));
        self.enabled
            && (!event.issue_is_pr || self.on_pull_requests)
            && (!self.skip_forks || !is_pr || event.pr_from_fork == Some(false))
            && !(self.skip_drafts && event.pr_draft)
            && self.pull_request.is_none_or(|wanted| wanted == is_pr)
            && (self.events.is_empty() || self.events.contains(&event.event))
            && (self.actions.is_empty() || contains(&self.actions, &event.action))
            && self.is_for(&event.repo)
            && (self.branches.is_empty() || any_glob(&self.branches, event.rule_branch()))
            && (self.authors.is_empty() || (has_author && contains(&self.authors, event.author())))
            && (self.labels.is_empty() || labelled(&self.labels))
            && !labelled(&self.exclude_labels)
    }

    /// [`Self::could_match`] for another run after an earlier one.
    pub fn could_restart(&self, event: &GitHubEvent) -> bool {
        if !(event.pr_conflicts && self.restart_on_conflict) {
            return self.could_match(event);
        }
        let mut event = event.clone();
        event.labels.retain(|label| !contains(&self.restart_ignores_labels, label));
        self.could_match(&event)
    }

    pub fn allows_conclusion(&self, conclusion: &str) -> bool {
        self.conclusions.is_empty() || contains(&self.conclusions, conclusion)
    }
}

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

/// Carrier writes to no branch with such a name.
pub(super) fn is_protected(branch: &str) -> bool {
    PROTECTED_BRANCHES.contains(&branch.to_lowercase().as_str())
}

impl AutoMergePolicy {
    fn validate(&self) -> Result<()> {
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
        if pr["state"] != "open" || pr["merged"] == true {
            Some("the pull request is not open".into())
        } else if pr["draft"] == true {
            Some("the pull request is a draft".into())
        } else if is_protected(&base) {
            Some(format!("merging into '{base}' is never allowed"))
        } else if !contains(&self.base_branches, &base) {
            Some(format!("base branch '{base}' is not in the auto-merge allowlist"))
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

/// The stored policy. Only [`Self::parse`] builds one from input.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GitHubPolicy {
    #[serde(default)]
    pub rules: Vec<Rule>,
    #[serde(default)]
    pub auto_merge: AutoMergePolicy,
    /// Dependabot group name → the largest update type the group allows.
    #[serde(default)]
    pub dependabot_groups: BTreeMap<String, UpdateType>,
}

impl GitHubPolicy {
    /// Parse, normalize and validate a policy.
    pub fn parse(value: Value) -> Result<Self> {
        let mut policy: Self =
            serde_json::from_value(value).map_err(|e| Error::Invalid(format!("invalid GitHub policy: {e}")))?;
        policy.rules.iter_mut().try_for_each(Rule::normalize)?;
        policy.auto_merge.validate()?;
        let mut names = BTreeSet::new();
        if let Some(twice) = policy.rules.iter().find(|r| !names.insert(r.name.as_str())) {
            return Err(Error::Invalid(format!("rule names must be unique: '{}'", twice.name)));
        }
        let groups = std::mem::take(&mut policy.dependabot_groups);
        policy.dependabot_groups = groups
            .into_iter()
            .map(|(name, largest)| (name.trim().to_lowercase(), largest))
            .filter(|(name, _)| !name.is_empty())
            .collect();
        Ok(policy)
    }

    /// Every rule that matches, in policy order.
    pub fn matching<'a>(&'a self, event: &'a GitHubEvent) -> impl Iterator<Item = &'a Rule> {
        self.rules.iter().filter(|rule| rule.matches(event))
    }

    /// Whether a rule looks at pull request details a check event does not
    /// carry, so they must be fetched.
    pub fn needs_pull_request(&self) -> bool {
        self.rules.iter().any(|r| {
            r.enabled
                && (r.action == RuleAction::AutoMerge
                    || r.skip_forks
                    || r.skip_drafts
                    || r.on_conflict
                    || !(r.authors.is_empty()
                        && r.labels.is_empty()
                        && r.exclude_labels.is_empty()
                        && r.update_types.is_empty()))
        })
    }
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;

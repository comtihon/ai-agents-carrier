//! Routing policy of the GitHub integration: rules and the merge guards.
//!
//! Stored from the UI (`integrations` / `github_policy`), independent of where
//! the App credentials come from. Rules are tried in order and the first
//! enabled one that matches decides, with one exception: a
//! `wait_for_all_checks` rule whose conclusions no check has leaves the event
//! to the next matching rule (see [`super::gate`]).

mod auto_merge;
mod merge_queue;

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::ports::glob_match;
use carrier_core::{Error, Result, Value};
use serde::{Deserialize, Deserializer, Serialize};

use super::base::is_base_fix;
use super::events::{EventKind, GitHubEvent};
use super::forks::is_fork_update;
use super::update_type::UpdateType;
use crate::shared::json::string_list;

pub(super) use auto_merge::is_protected;
pub use auto_merge::{AutoMergePolicy, Checks, MergeMethod};
#[cfg(test)]
pub(super) use merge_queue::deciding_files;
pub use merge_queue::{MergeQueuePolicy, QueueMode, Queued, Unapproved};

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
    /// Of a rule a setup installed: which one it is, whatever people changed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub origin: String,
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
    /// With `update_types`: also updates of Dependabot of any other size that have
    /// commits which are not Dependabot's own, a merge of the base branch
    /// included. What merges plain updates leaves those alone.
    #[serde(default, skip_serializing_if = "is_off")]
    pub include_edited: bool,
    /// `true`: only events about a pull request; `false`: none of them.
    #[serde(default)]
    pub pull_request: Option<bool>,
    /// Match `issues` / `issue_comment` events of pull request conversations.
    #[serde(default)]
    pub on_pull_requests: bool,
    pub action: RuleAction,
    #[serde(default)]
    pub workflow_id: String,
    /// Whose pull requests with a branch of carrier's own are carrier's; set
    /// when the policy is read.
    #[serde(skip)]
    pub own_bot: String,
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
    /// An event that arrives while a run works on the pull request gets its run
    /// when that one is over (see [`super::followups`]). Not for a workflow
    /// that pushes: it would answer its own commits.
    #[serde(default, skip_serializing_if = "is_off")]
    pub catch_up: bool,
    /// Rules, by name or origin, this one makes room for: it leaves alone the
    /// pull requests they are about, as long as they are there and switched on
    /// (see [`super::precedence`]).
    #[serde(default, deserialize_with = "clean", skip_serializing_if = "Vec::is_empty")]
    pub yields_to: Vec<String>,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a reference
fn is_off(option: &bool) -> bool {
    !option
}

pub(super) fn contains(list: &[String], value: &str) -> bool {
    list.iter().any(|item| item.to_lowercase() == value.to_lowercase())
}

fn is_repository(name: &str) -> bool {
    let part = |part: &str| {
        !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    name.split_once('/').is_some_and(|(owner, repo)| part(owner) && part(repo))
}

pub(super) fn any_glob(patterns: &[String], value: &str) -> bool {
    patterns.iter().any(|p| glob_match(&p.to_lowercase(), &value.to_lowercase()))
}

impl Rule {
    fn normalize(&mut self) -> Result<()> {
        self.name = self.name.trim().to_owned();
        self.origin = self.origin.trim().to_owned();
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
        if self.catch_up && (self.dedupe != Dedupe::PrHead || self.wait_for_all_checks) {
            return invalid("catch_up is for dedupe: pr_head without wait_for_all_checks, which the sweep looks after");
        }
        if self.include_edited && self.update_types.is_empty() {
            return invalid("include_edited adds to update_types, and without those the rule takes every size already");
        }
        if self.include_edited && !workflow {
            return invalid("include_edited applies only to action: workflow, which validates what others added");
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

    /// Whether the rule is about this action of `pull_request` events.
    pub(super) fn hears(&self, action: &str) -> bool {
        self.events.contains(&EventKind::PullRequest) && (self.actions.is_empty() || contains(&self.actions, action))
    }

    /// Whether the rule waits for every check before it starts its workflow.
    pub fn is_wait_rule(&self) -> bool {
        self.enabled && self.wait_for_all_checks && self.action == RuleAction::Workflow
    }

    pub fn matches(&self, event: &GitHubEvent) -> bool {
        // Of a waiting rule, `conclusions` applies to all checks of the commit,
        // which only the gate knows: the last one to finish may be `skipped`.
        let conclusions = self.wait_for_all_checks || self.allows_conclusion(&event.conclusion);
        conclusions && self.matches_but_for_checks(event)
    }

    /// [`Self::matches`], whatever `conclusions` says.
    pub(super) fn matches_but_for_checks(&self, event: &GitHubEvent) -> bool {
        let size = event.size_for_rules().unwrap_or(UpdateType::Major);
        let update_types = self.update_types.is_empty() || (event.pr_number.is_some() && self.takes(size, event));
        update_types && self.could_match(event)
    }

    /// Whether `update_types` lets the update of `event` through, whose size
    /// for rules is `size`.
    pub(super) fn takes(&self, size: UpdateType, event: &GitHubEvent) -> bool {
        self.update_types.contains(&size) || (self.include_edited && event.pr_edited == Some(true))
    }

    /// [`Self::matches`] without the filters a listed pull request cannot
    /// answer yet (update type, conclusions). `false` means it costs no API
    /// call on this rule's behalf.
    pub fn could_match(&self, event: &GitHubEvent) -> bool {
        let is_pr = event.pr_number.is_some();
        let has_author = is_pr || event.event.is_issue();
        let labelled = |wanted: &[String]| wanted.iter().any(|label| contains(&event.labels, label));
        self.enabled
            && !is_base_fix(event, &self.own_bot)
            && !is_fork_update(event, &self.own_bot)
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

/// The stored policy. Only [`Self::parse`] builds one from input.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GitHubPolicy {
    #[serde(default)]
    pub rules: Vec<Rule>,
    #[serde(default)]
    pub auto_merge: AutoMergePolicy,
    #[serde(default, skip_serializing_if = "MergeQueuePolicy::is_unset")]
    pub merge_queue: MergeQueuePolicy,
    /// Dependabot group name → the largest update type the group allows.
    #[serde(default)]
    pub dependabot_groups: BTreeMap<String, UpdateType>,
    /// Public repositories (globs) where a review may use tickets and internal
    /// documents, although everybody can read its comments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub research_in_public_repos: Vec<String>,
    /// Repositories (`owner/name`) where agents may look up how things run, for
    /// pull requests in private repositories of the same owner, those of bots
    /// included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub research_repositories: Vec<String>,
}

impl GitHubPolicy {
    /// Parse, normalize and validate a policy.
    pub fn parse(value: Value) -> Result<Self> {
        let mut policy: Self =
            serde_json::from_value(value).map_err(|e| Error::Invalid(format!("invalid GitHub policy: {e}")))?;
        policy.rules.iter_mut().try_for_each(Rule::normalize)?;
        policy.auto_merge.validate()?;
        policy.merge_queue.normalize()?;
        policy.check_yielding()?;
        let allowed = std::mem::take(&mut policy.research_in_public_repos);
        policy.research_in_public_repos =
            allowed.into_iter().map(|repo| repo.trim().to_owned()).filter(|repo| !repo.is_empty()).collect();
        if let Some(bad) = policy.research_in_public_repos.iter().find(|repo| !repo.contains('/')) {
            return Err(Error::Invalid(format!("research_in_public_repos: '{bad}' is not owner/name")));
        }
        let listed = std::mem::take(&mut policy.research_repositories);
        policy.research_repositories =
            listed.into_iter().map(|repo| repo.trim().to_owned()).filter(|repo| !repo.is_empty()).collect();
        // Named one by one: a pattern could take in what nobody thought of.
        if let Some(bad) = policy.research_repositories.iter().find(|repo| !is_repository(repo)) {
            return Err(Error::Invalid(format!("research_repositories: '{bad}' is not owner/name")));
        }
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
        self.rules.iter().filter(|rule| rule.matches(event) && !self.yields(rule, event))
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
                    || !r.yields_to.is_empty()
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

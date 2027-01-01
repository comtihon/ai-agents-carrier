//! Which App a `github` step acts as and what its changes may do. Fixed when
//! the workflow is stored: a template must not choose either.

use std::collections::BTreeSet;

use carrier_core::{Error, Result};

use super::{GitHubConfig, Operation};
use crate::github::apps::check_name;
use crate::github::reviews::Verdict;
use crate::github::sync::{Kind, Policy};
use crate::shared::json::string_list;

impl Operation {
    /// Whether it writes, or looks at what another step wrote or will write.
    fn takes_app(self) -> bool {
        // The label and comment of `approve` are always the main App's: the
        // merge workflow must know them again.
        !matches!(
            self,
            Self::GetIssue
                | Self::CheckPrOpen
                | Self::CheckMergeable
                | Self::CheckBase
                | Self::RetryChecks
                | Self::FixBase
                | Self::Approve
                | Self::CheckMoved
        )
    }

    fn takes_change(self) -> bool {
        matches!(self, Self::CheckChange | Self::CommitChange)
    }
}

/// Checked options of a step.
#[derive(Debug, Default)]
pub(super) struct Options {
    /// `None` = the main App.
    pub app: Option<String>,
    pub fallback_app: Option<String>,
    /// Of `check_change` and `commit_change`.
    pub policy: Option<Policy>,
}

fn invalid<T>(message: String) -> Result<T> {
    Err(Error::Invalid(message))
}

impl Options {
    pub fn of(config: &GitHubConfig) -> Result<Self> {
        let operation = config.operation;
        let name = |field: &str, value: &Option<String>, fits: bool| -> Result<Option<String>> {
            let Some(name) = value.as_deref().map(str::trim).filter(|name| !name.is_empty()) else { return Ok(None) };
            if !fits {
                return invalid(format!("{} takes no {field}", operation.as_str()));
            }
            check_name(name).map_err(|error| Error::Invalid(format!("{field}: {error}")))?;
            Ok(Some(name.to_owned()))
        };
        let app = name("app", &config.app, operation.takes_app())?;
        let brings = matches!(operation, Operation::SyncBranch | Operation::ForwardBase | Operation::FixBase);
        let fallback_app = name("fallback_app", &config.fallback_app, brings)?;
        if operation == Operation::ForwardBase && config.expected_head_sha.is_none() {
            return invalid("forward_base needs expected_head_sha: the commit that was validated".into());
        }
        if (operation == Operation::CheckMoved) != config.since.is_some() {
            return invalid("check_moved, and only that, needs since: the base_sha of the sync_branch step".into());
        }
        let reviews = operation == Operation::SubmitReview;
        let subject = [&config.expected_head_sha, &config.expected_base_branch];
        if operation == Operation::Approve && subject.iter().any(|field| field.is_none()) {
            return invalid("approve needs expected_head_sha and expected_base_branch: what was validated".into());
        }
        if reviews && (config.verdict.is_none() || subject.iter().any(|field| field.is_none())) {
            let needs = "submit_review needs verdict, expected_head_sha and expected_base_branch: what was reviewed";
            return invalid(needs.into());
        }
        if config.approve_when_ready.is_some() && config.verdict != Some(Verdict::Comment) {
            return invalid("approve_when_ready is for submit_review with verdict comment".into());
        }
        if config.passed && config.verdict != Some(Verdict::Comment) {
            return invalid("passed is for submit_review with verdict comment".into());
        }
        if config.all && operation != Operation::DismissReviews {
            return invalid(format!("{} takes no all", operation.as_str()));
        }
        if operation != Operation::FixBase && config.diagnosis.is_some() {
            return invalid(format!("{} takes no diagnosis", operation.as_str()));
        }
        if operation != Operation::ReadChange && config.max_chars.is_some() {
            return invalid(format!("{} takes no max_chars", operation.as_str()));
        }
        if !reviews && config.verdict.is_some() {
            return invalid(format!("{} takes no verdict", operation.as_str()));
        }
        if config.approved_by.is_some() && operation != Operation::CommitChange {
            return invalid(format!("{} takes no approved_by", operation.as_str()));
        }
        let paths = string_list(&config.paths);
        if !operation.takes_change() {
            let given = [&config.change, &config.checked, &config.paths].iter().any(|value| !value.is_null());
            if given || config.allow.is_some() {
                return invalid(format!("{} takes no change, checked, paths or allow", operation.as_str()));
            }
            return Ok(Self { app, fallback_app, policy: None });
        }
        if config.change.is_null() {
            return invalid(format!("{} needs change, the proposed edits", operation.as_str()));
        }
        if config.checked.is_null() == (operation == Operation::CommitChange) {
            return invalid("commit_change, and only that, needs checked: the result of the check_change step".into());
        }
        if paths.is_empty() || paths.iter().any(|path| path.contains(['{', '}'])) {
            return invalid(format!("{} needs paths: fixed globs of the files it may change", operation.as_str()));
        }
        let allow = config.allow.clone().unwrap_or_else(|| BTreeSet::from(Kind::DEFAULT));
        if allow.is_empty() {
            return invalid("allow is empty, so no change could pass; leave it out for the versions".into());
        }
        Ok(Self { app, fallback_app, policy: Some(Policy { paths, allow }) })
    }
}

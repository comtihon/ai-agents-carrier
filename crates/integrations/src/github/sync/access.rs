//! What an agent's grant lets carrier write to GitHub for it.

use carrier_core::model::WorkflowRef;
use carrier_core::{Error, Result};

use super::Branches;
use crate::github::api::{Installation, Repo};
use crate::github::pull_guard::{state_of, PullState};
use crate::github::tokens::WORKFLOWS;
use crate::github::{GitHub, Permissions};

/// The limits of the grant. The token carrier writes with has them too.
#[derive(Clone, Copy)]
pub(crate) struct AgentAccess<'a> {
    pub github: &'a GitHub,
    pub repositories: &'a [String],
    pub permissions: &'a Permissions,
    /// The App the workflow's author named for merges that bring workflow
    /// files along. The agent neither chooses it nor gets a token of it.
    pub fallback_app: Option<&'a str>,
    /// The workflow that author wrote, for the limits of that App.
    pub workflow: Option<&'a WorkflowRef>,
}

impl AgentAccess<'_> {
    /// Whether the grant is for writing. No repositories means all of the
    /// installation, which is too much for writing; no permissions means a
    /// token without limits.
    pub fn can_write(&self) -> bool {
        let contents = self.permissions.get("contents").is_some_and(|level| level == "write");
        !self.repositories.is_empty() && (self.permissions.is_empty() || contents)
    }

    /// Whether it may push workflow files, which takes an explicit permission.
    pub(super) fn can_change_workflows(&self) -> bool {
        self.permissions.get(WORKFLOWS).is_some_and(|level| level == "write")
    }

    /// Whether it may read what the permission `name` is for.
    pub fn can_read(&self, name: &str) -> bool {
        self.permissions.is_empty() || self.permissions.contains_key(name)
    }

    /// The repository, when this agent may read it. No repositories means all
    /// of the installation, as for GitHub's own tools.
    pub fn readable(&self, name: &str) -> Result<Repo> {
        let repo = Repo::parse(name)?;
        if !self.repositories.is_empty() {
            self.check_listed(&repo)?;
        }
        Ok(repo)
    }

    fn check_listed(&self, repo: &Repo) -> Result<()> {
        if self.repositories.iter().any(|listed| listed.eq_ignore_ascii_case(repo.as_str())) {
            return Ok(());
        }
        Err(Error::Forbidden(format!("{} is not one of this step's github_repositories", repo.as_str())))
    }

    /// The repository, when this agent may write to it.
    pub(super) fn repo(&self, name: &str) -> Result<Repo> {
        let repo = Repo::parse(name)?;
        self.check_listed(&repo)?;
        if !self.can_write() {
            return Err(Error::Forbidden("this agent may not write to the repository (contents: write)".into()));
        }
        Ok(repo)
    }

    /// The branches of an open pull request whose head carrier may write to.
    pub(super) async fn branches(&self, repo: &Repo, number: u64) -> Result<(Installation, Branches)> {
        let client = self.github.narrowed(self.repositories, self.permissions).await?;
        let pr = client.pull(repo, number).await?;
        if let PullState::Over(reason) = state_of(&pr, repo, number) {
            return Err(Error::Conflict(reason));
        }
        let branches = Branches::of(&client, repo, &pr).await?.map_err(Error::Forbidden)?;
        Ok((client, branches))
    }
}

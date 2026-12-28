//! Keeping forks up to date with the repository they come from.
//!
//! [`batch`] is the step: it takes every fork once and works on a few at a time.
//! [`update`] looks at one of them. When its upstream has something new, that is
//! put on a branch of carrier's own in the fork, with a pull request into the
//! branch that is kept up to date ([`pulls`]), and the workflow that fixes pull
//! requests merges, repairs and validates it like any other. Changes of files
//! that Actions run have to pass before anything is pushed ([`gate`]); those
//! that do not are left out ([`left_out`]). Without anything new no agent starts.

mod batch;
mod gate;
mod left_out;
mod origin;
mod pulls;
mod runs;
mod update;

use std::collections::BTreeMap;

use carrier_core::{Error, Object, Result};
use serde::{Deserialize, Serialize};

use super::api::{Installation, Repo};
use super::events::GitHubEvent;
use super::settings::GitHub;
use super::sync::Commits;
use crate::shared::http::ApiResult;
use crate::shared::json::text;

pub(super) use batch::ForksNode;
use origin::Origin;

/// Branches with what upstream has begin with this.
pub(super) const BRANCH: &str = "carrier/upstream-sync-";

/// Whether the event is about a pull request of this module. No rule is about
/// those: they have their run already. `bot` is carrier's own login: anybody
/// who may push can call a branch so.
pub(super) fn is_fork_update(event: &GitHubEvent, bot: &str) -> bool {
    may_be_fork_update(event) && event.pr_from_fork == Some(false) && event.pr_author.eq_ignore_ascii_case(bot)
}

/// The same before the pull request was read.
pub(super) fn may_be_fork_update(event: &GitHubEvent) -> bool {
    event.pr_number.is_some() && event.head_branch.starts_with(BRANCH)
}

/// Which repositories are kept up to date.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    /// Every fork the App is installed on that has changes of its own.
    #[default]
    Auto,
    /// Those that are listed, whether they have changes or not.
    Only,
    /// As `auto`, without those that are listed.
    Except,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Follow {
    #[default]
    Branch,
    /// The latest one that is published and no pre-release.
    Release,
}

/// What differs for one fork.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    /// The branch that is kept up to date; the default branch.
    target: Option<String>,
    /// The branch it gets the changes of; the default branch of upstream.
    upstream: Option<String>,
    follow: Follow,
    /// GitHub's number of the repository it comes from, to confirm a new one.
    #[serde(deserialize_with = "origin::number")]
    upstream_id: Option<u64>,
}

/// The forks a step or a setup is about.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(super) struct Selection {
    mode: Mode,
    repositories: Vec<String>,
    settings: BTreeMap<String, Settings>,
}

fn is_listed(list: &[String], repo: &str) -> bool {
    list.iter().any(|name| name.trim().eq_ignore_ascii_case(repo))
}

impl Selection {
    /// Reads the fields `mode`, `repositories` and `settings` of `fields`.
    pub fn of(fields: &Object) -> Result<Self> {
        let selection: Self =
            serde_json::from_value(fields.clone().into()).map_err(|e| Error::Invalid(format!("sync_forks: {e}")))?;
        selection
            .repositories
            .iter()
            .chain(selection.settings.keys())
            .try_for_each(|name| Repo::parse(name).map(drop))?;
        Ok(selection)
    }

    /// The repositories to look at, and what could not be asked.
    pub async fn chosen(&self, github: &GitHub) -> Result<(Vec<Chosen>, Vec<String>)> {
        if self.mode == Mode::Only {
            let listed = |name: &String| Chosen { repo: name.trim().to_owned(), listed: true };
            return Ok((self.repositories.iter().map(listed).collect(), Vec::new()));
        }
        let (mut names, silent) = github.forks().await?;
        names.retain(|name| self.mode == Mode::Auto || !is_listed(&self.repositories, name));
        Ok((names.into_iter().map(|repo| Chosen { repo, listed: false }).collect(), silent))
    }

    /// Whether only listed repositories are updated.
    pub fn is_listed_only(&self) -> bool {
        self.mode == Mode::Only
    }

    fn settings_of(&self, repo: &str) -> Settings {
        let found = self.settings.iter().find(|(name, _)| name.trim().eq_ignore_ascii_case(repo));
        found.map(|(_, settings)| settings.clone()).unwrap_or_default()
    }

    /// The fork as GitHub shows it; the inner error says why it is none that
    /// can be kept up to date.
    pub async fn read(&self, client: &Installation, repo: &Repo) -> ApiResult<Result<Fork, String>> {
        let view = client.get(&format!("/repos/{}", repo.as_str()), "reading the repository").await?;
        if view["fork"] != true {
            return Ok(Err("it is not a fork".into()));
        }
        if view["archived"] == true {
            return Ok(Err("it is archived".into()));
        }
        let Ok(parent) = Repo::parse(&text(&view["parent"]["full_name"])) else {
            return Ok(Err("GitHub does not say what it was forked from".into()));
        };
        let Settings { target, upstream, follow, upstream_id } = self.settings_of(repo.as_str());
        let (Some(id), Some(parent_id)) = (view["id"].as_u64(), view["parent"]["id"].as_u64()) else {
            return Ok(Err("GitHub does not say which repository it was forked from".into()));
        };
        let origin = Origin { fork: id, id: parent_id, confirmed: upstream_id };
        let source = match follow {
            Follow::Release => Source::LatestRelease,
            Follow::Branch => Source::Branch(upstream.unwrap_or_else(|| text(&view["parent"]["default_branch"]))),
        };
        let target = target.unwrap_or_else(|| text(&view["default_branch"]));
        let allows_merge_commits = view["allow_merge_commit"] != false;
        Ok(Ok(Fork { repo: repo.clone(), parent, origin, target, source, allows_merge_commits }))
    }
}

/// A repository of a [`Selection`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Chosen {
    pub repo: String,
    /// Somebody named it, so it is also updated without changes of its own.
    pub listed: bool,
}

/// Where a fork gets its changes from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    Branch(String),
    LatestRelease,
}

#[derive(Debug, Clone)]
pub(super) struct Fork {
    repo: Repo,
    parent: Repo,
    origin: Origin,
    /// The branch that is kept up to date.
    pub target: String,
    source: Source,
    pub allows_merge_commits: bool,
}

/// How far a fork is behind.
pub(super) struct Lag {
    tip: Tip,
    /// The target as `ours`, upstream as `theirs`.
    commits: Commits,
    /// Commits the target lacks.
    pub behind: u64,
    /// Whether the target has anything upstream did not have at their last
    /// common commit.
    pub has_changes: bool,
}

/// What upstream has now.
#[derive(Debug, Clone, Serialize)]
struct Tip {
    repo: String,
    /// Its branch or tag.
    name: String,
    sha: String,
}

impl Fork {
    /// Where the changes come from, for people.
    pub fn origin(&self) -> String {
        match &self.source {
            Source::Branch(branch) => format!("{} ({branch})", self.parent.as_str()),
            Source::LatestRelease => format!("the latest release of {}", self.parent.as_str()),
        }
    }

    /// The inner error says why there is none.
    async fn tip(&self, client: &Installation) -> ApiResult<Result<Tip, String>> {
        let (name, sha) = match &self.source {
            Source::Branch(branch) => (branch.clone(), client.branch_sha(&self.parent, branch).await),
            Source::LatestRelease => {
                let path = format!("/repos/{}/releases/latest", self.parent.as_str());
                let tag =
                    client.get(&path, "reading the latest release").await.map(|release| text(&release["tag_name"]));
                match tag {
                    Ok(tag) => {
                        let commit = client.commit(&self.parent, &tag).await;
                        (tag, commit.map(|commit| text(&commit["sha"])))
                    }
                    Err(error) => (String::new(), Err(error)),
                }
            }
        };
        match sha {
            Ok(sha) if !sha.is_empty() => Ok(Ok(Tip { repo: self.parent.as_str().to_owned(), name, sha })),
            Err(error) if !error.is(404) => Err(error),
            _ => Ok(Err(format!("carrier does not find {}", self.origin()))),
        }
    }

    /// Compare the target with upstream. The inner error says why upstream has
    /// nothing to compare with.
    pub async fn lag(&self, client: &Installation) -> ApiResult<Result<Lag, String>> {
        let tip = match self.tip(client).await? {
            Ok(tip) => tip,
            Err(why) => return Ok(Err(why)),
        };
        let target = client.branch_sha(&self.repo, &self.target).await?;
        let compared = client.compare(&self.repo, &tip.sha, &target).await?;
        let commits = Commits { base: compared.merge_base, ours: target, theirs: tip.sha.clone() };
        // Commits that change nothing, such as earlier merges, are no changes.
        let has_changes = commits.base != commits.ours
            && client.tree_id(&self.repo, &commits.base).await? != client.tree_id(&self.repo, &commits.ours).await?;
        Ok(Ok(Lag { tip, commits, behind: compared.behind, has_changes }))
    }

    /// Whether carrier may move the target itself. Else a pull request is
    /// merged there, by a person or by the repository's own workflow.
    pub async fn is_writable(&self, client: &Installation) -> ApiResult<bool> {
        Ok(!client.is_branch_protected(&self.repo, &self.target).await?)
    }
}

impl GitHub {
    /// The forks the App is installed on, without archived ones, and the
    /// accounts whose repositories GitHub did not list.
    pub(super) async fn forks(&self) -> Result<(Vec<String>, Vec<String>)> {
        let (mut names, mut silent) = (Vec::new(), Vec::new());
        for installation in self.installations().await?.into_iter().filter(|i| !i.details.suspended) {
            match self.client(installation.number()).await?.repositories().await {
                Ok(all) => {
                    let forks = all.iter().filter(|repo| repo["fork"] == true && repo["archived"] != true);
                    names.extend(forks.map(|repo| text(&repo["full_name"])));
                }
                Err(error) => silent.push(format!("{}: {error}", installation.details.account)),
            }
        }
        names.sort_unstable();
        names.dedup();
        Ok((names, silent))
    }
}

#[cfg(test)]
mod tests;

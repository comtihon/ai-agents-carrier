//! Pull requests for the `git` step type: GitHub as a [`GitHost`].

mod earlier;

use async_trait::async_trait;
use carrier_core::{Error, Result, Value};

use super::api::{Installation, Repo};
use super::apps::check_name;
use super::pull_guard::{state_of, PullState};
use super::reviews::Pull;
use super::settings::GitHub;
use super::steps::GitHubTrigger;
use crate::git::{Change, FileDiff, Gap, GitHost, Now, Review, State, Wanted};
use crate::shared::json::{cut, items, text};

const PAGE: usize = 100;
/// GitHub lists no more.
const MAX_FILES: usize = 3000;

/// A pull request, read as the main App.
struct PullRequest {
    client: Installation,
    repo: Repo,
    number: u64,
    /// The App whose reviews are carrier's.
    slug: String,
}

impl GitHub {
    /// What GitHub calls the App `app`, else the main one. The name in the
    /// settings is not enough here: it may be another App's, whose reviews are
    /// not carrier's.
    async fn reviewer(&self, app: Option<&str>) -> Result<String> {
        let Some(app) = app else {
            let unknown = || Error::Unavailable("GitHub does not say what carrier's App is called; try again".into());
            return self.status().await.app_slug.filter(|slug| !slug.is_empty()).ok_or_else(unknown);
        };
        check_name(app)?;
        if self.app(app).config().await?.is_none() {
            return Err(Error::Conflict(self.what_is_missing(app)));
        }
        self.slug_of(app).await
    }
}

#[async_trait]
impl GitHost for GitHub {
    fn name(&self) -> &'static str {
        "GitHub"
    }

    fn trigger(&self) -> (&'static str, &'static str) {
        GitHubTrigger::EVENTS
    }

    async fn is_configured(&self) -> Result<bool> {
        Ok(self.config().await?.is_some())
    }

    async fn open(&self, wanted: &Wanted<'_>) -> Result<Box<dyn Change>> {
        let repo = Repo::parse(wanted.repo)?;
        let invalid = |_| Error::Invalid(format!("not a pull request number: '{}'", cut(wanted.number, 40)));
        let number = wanted.number.parse().map_err(invalid)?;
        // That of another repository may not reach this one.
        let is_about_it = text(&wanted.event["repo"]).trim().eq_ignore_ascii_case(repo.as_str());
        let installation = if is_about_it { text(&wanted.event["installation_id"]) } else { String::new() };
        let client = self.client_for(&installation, repo.as_str()).await?;
        let slug = self.reviewer(wanted.app).await?;
        Ok(Box::new(PullRequest { client, repo, number, slug }))
    }
}

/// From GitHub's entry for a file.
fn diff(file: &Value) -> FileDiff {
    let count = |field: &str| file[field].as_u64().unwrap_or_default();
    FileDiff {
        path: text(&file["filename"]),
        previous: file["previous_filename"].as_str().map(str::to_owned),
        status: text(&file["status"]),
        added: count("additions"),
        removed: count("deletions"),
        patch: file["patch"].as_str().map(str::to_owned),
    }
}

/// Whether the entry is about `head`. After a push GitHub can still list the
/// files of the commit before. A removed file is linked where it last was.
fn is_at(file: &Value, head: &str) -> bool {
    let commit = file["contents_url"].as_str().and_then(|url| url.rsplit_once("?ref=")).map(|(_, commit)| commit);
    file["status"] == "removed" || commit.is_none_or(|commit| commit.eq_ignore_ascii_case(head))
}

impl PullRequest {
    fn pull(&self) -> Pull<'_> {
        Pull { client: &self.client, repo: &self.repo, number: self.number }
    }
}

#[async_trait]
impl Change for PullRequest {
    async fn now(&self) -> Result<Now> {
        let pr = self.client.pull(&self.repo, self.number).await?;
        Ok(match state_of(&pr, &self.repo, self.number) {
            PullState::Over(reason) => Now::Over(reason),
            PullState::Open(_) => Now::Open(State {
                head: text(&pr["head"]["sha"]),
                base: text(&pr["base"]["ref"]),
                title: text(&pr["title"]),
                description: text(&pr["body"]),
                count: pr["changed_files"].as_u64(),
            }),
        })
    }

    async fn files(&self, head: &str) -> Result<Option<Vec<FileDiff>>> {
        let mut files = Vec::new();
        for page in 1..=MAX_FILES / PAGE {
            let (repo, number) = (self.repo.as_str(), self.number);
            let path = format!("/repos/{repo}/pulls/{number}/files?per_page={PAGE}&page={page}");
            let batch = self.client.get(&path, "listing the files of the pull request").await?;
            if !items(&batch).iter().all(|file| is_at(file, head)) {
                return Ok(None);
            }
            files.extend(items(&batch).iter().map(diff));
            if items(&batch).len() < PAGE {
                break;
            }
        }
        Ok(Some(files))
    }

    async fn last_review(&self) -> Result<Result<Review, Gap>> {
        Ok(earlier::last_review(&self.pull(), &self.slug).await?)
    }

    async fn since(&self, from: &str, head: &str) -> Result<Result<Vec<FileDiff>, Gap>> {
        Ok(earlier::since(&self.pull(), from, head).await?)
    }
}

#[cfg(test)]
mod tests;

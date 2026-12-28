//! Connected installations of the App, and which one serves a repository.

use carrier_core::model::Document;
use carrier_core::{Error, Result, Value};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

use super::settings::{GitHub, GitHubConfig};
use crate::shared::json::{first_text, items, text};
use crate::shared::settings::Source;

fn selected() -> String {
    "selected".into()
}

/// What is known about an installation besides its id.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Details {
    /// Login of the account it is installed on.
    #[serde(default)]
    pub account: String,
    /// `Organization` or `User`.
    #[serde(default)]
    pub account_type: String,
    /// `all` or `selected`.
    #[serde(default = "selected")]
    pub repository_selection: String,
    /// `owner/name` of the repositories it covers.
    #[serde(default)]
    pub repositories: Vec<String>,
    /// Suspended on GitHub: nothing is done in it.
    #[serde(default)]
    pub suspended: bool,
    /// Its settings page on GitHub.
    #[serde(default)]
    pub html_url: String,
    /// Who connected it.
    #[serde(default)]
    pub created_by: Option<String>,
    /// When it was connected.
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    /// When it was last read from GitHub.
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

/// Ids are numbers in documents of older carriers.
fn id_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Value::deserialize(deserializer).map(|id| text(&id))
}

/// A connected installation as stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitHubInstallation {
    /// The installation id.
    #[serde(alias = "_id", deserialize_with = "id_text")]
    pub id: String,
    /// Everything else.
    #[serde(flatten)]
    pub details: Details,
}

impl Document for GitHubInstallation {
    const COLLECTION: &'static str = "github_installations";
    const KIND: &'static str = "GitHub installation";
    fn id(&self) -> &str {
        &self.id
    }
}

impl GitHubInstallation {
    /// The id as GitHub writes it; 0 for a malformed one, which no
    /// installation has.
    pub fn number(&self) -> u64 {
        self.id.parse().unwrap_or_default()
    }
}

/// An installation as the API shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InstallationView {
    /// The installation id.
    pub installation_id: u64,
    /// Everything else.
    #[serde(flatten)]
    pub details: Details,
}

impl From<GitHubInstallation> for InstallationView {
    fn from(stored: GitHubInstallation) -> Self {
        Self { installation_id: stored.number(), details: stored.details }
    }
}

/// Copy what GitHub reports about an installation; repositories and origin stay.
pub(super) fn apply_view(details: &mut Details, view: &Value) {
    details.account = text(&view["account"]["login"]);
    details.account_type = first_text([&view["account"]["type"], &view["target_type"]]);
    details.repository_selection = match text(&view["repository_selection"]) {
        s if s.is_empty() => selected(),
        s => s,
    };
    details.suspended = !view["suspended_at"].is_null();
    details.html_url = text(&view["html_url"]);
}

pub(super) fn repository_names(list: &Value) -> Vec<String> {
    items(list).iter().map(|r| text(&r["full_name"])).filter(|n| !n.is_empty()).collect()
}

impl GitHub {
    /// Every connected installation, by id.
    pub async fn installations(&self) -> Result<Vec<GitHubInstallation>> {
        let mut all = self.deps.installations.list().await?;
        all.sort_by_key(GitHubInstallation::number);
        all.dedup_by_key(|i| i.number());
        Ok(all)
    }

    /// One connected installation.
    pub async fn installation(&self, id: u64) -> Result<Option<GitHubInstallation>> {
        if let Some(found) = self.deps.installations.get(&id.to_string()).await? {
            return Ok(Some(found));
        }
        // Older documents have a numeric id, which a lookup by text misses.
        Ok(self.deps.installations.list().await?.into_iter().find(|i| i.number() == id))
    }

    pub(super) async fn store_installation(&self, id: u64, mut details: Details) -> Result<GitHubInstallation> {
        let now = Utc::now();
        details.created_at.get_or_insert(now);
        details.updated_at = Some(now);
        details.repositories.sort_unstable();
        details.repositories.dedup();
        let stored = GitHubInstallation { id: id.to_string(), details };
        self.deps.installations.put(&stored).await?;
        Ok(stored)
    }

    /// Stop acting in an installation; whether it was connected. The App stays
    /// installed on GitHub, its events are ignored from now on.
    pub async fn remove_installation(&self, id: u64) -> Result<bool> {
        let removed = self.deps.installations.delete(&id.to_string()).await?;
        if removed {
            tracing::info!(installation = id, "GitHub installation removed from carrier");
        }
        Ok(removed)
    }

    /// `GITHUB_APP_INSTALLATION_ID` names an installation of the deployment's
    /// App, not of one saved in the UI.
    fn default_installation(&self, config: &GitHubConfig) -> Option<u64> {
        (config.source == Source::Env).then(|| self.main.deployment.installation_id.trim().parse().ok()).flatten()
    }

    /// The installation that serves `repositories`: the one on their owner's
    /// account, else the deployment's default, else the only connected one.
    pub(super) async fn select_installation(&self, config: &GitHubConfig, repositories: &[String]) -> Result<u64> {
        let refuse = |message: String| Err(Error::Conflict(message));
        let mut owners: Vec<String> =
            repositories.iter().filter_map(|r| r.split_once('/')).map(|(o, _)| o.trim().to_lowercase()).collect();
        owners.sort_unstable();
        owners.dedup();
        if owners.len() > 1 {
            return refuse(format!(
                "the repositories belong to several owners ({}); one installation token covers one owner",
                owners.join(", ")
            ));
        }
        let connected = self.installations().await?;
        let usable = |i: &GitHubInstallation| {
            if i.details.suspended {
                return refuse(format!("the GitHub App installation on '{}' is suspended", i.details.account));
            }
            Ok(i.number())
        };
        let default = self.default_installation(config);
        if let Some(owner) = owners.first() {
            if let Some(found) = connected.iter().find(|i| i.details.account.to_lowercase() == *owner) {
                return usable(found);
            }
            if default.is_none() {
                return refuse(format!("no GitHub App installation on '{owner}' is connected to carrier"));
            }
        }
        if let Some(default) = default {
            // Trusted as configured, connected or not.
            return connected.iter().find(|i| i.number() == default).map_or(Ok(default), usable);
        }
        let active: Vec<_> = connected.iter().filter(|i| !i.details.suspended).collect();
        match active[..] {
            [only] => Ok(only.number()),
            [] => refuse("no GitHub App installation is connected to carrier".into()),
            _ => refuse(format!(
                "{} GitHub App installations are connected; name the repositories (owner/name) to choose one",
                active.len()
            )),
        }
    }

    /// Apply an `installation` or `installation_repositories` delivery to a
    /// connected installation; what happened. Unknown installations are not
    /// added: only the setup flow a super admin started connects one.
    pub(super) async fn sync_installation(&self, event: &str, payload: &Value) -> Result<String> {
        let Some(id) = payload["installation"]["id"].as_u64() else { return Ok("ignored".into()) };
        let action = text(&payload["action"]);
        let Some(known) = self.installation(id).await? else { return Ok("unknown_installation".into()) };
        let mut details = known.details;
        if event == "installation" {
            if action == "deleted" {
                self.deps.installations.delete(&known.id).await?;
                return Ok("deleted".into());
            }
            apply_view(&mut details, &payload["installation"]);
            if action == "created" && !payload["repositories"].is_null() {
                details.repositories = repository_names(&payload["repositories"]);
            }
            self.store_installation(id, details).await?;
            return Ok(if action.is_empty() { "updated".into() } else { action });
        }
        let removed = repository_names(&payload["repositories_removed"]);
        details.repositories.extend(repository_names(&payload["repositories_added"]));
        details.repositories.retain(|r| !removed.contains(r));
        let selection = text(&payload["repository_selection"]);
        if !selection.is_empty() {
            details.repository_selection = selection;
        }
        self.store_installation(id, details).await?;
        Ok(format!("repositories_{action}"))
    }
}

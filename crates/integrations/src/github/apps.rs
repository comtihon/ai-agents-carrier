//! GitHub Apps besides the main one, by the name steps give them.
//!
//! They only write, in one repository at a time and with a token that has no
//! more than the operation needs. Everything is read with the main App, and no
//! agent gets a token of theirs. [`GitHub::writer`] is the only way to write as
//! one, so that the [`super::limits`] hold for every write.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use carrier_core::{Error, Result};
use tokio::time::Instant;

use super::api::{Installation, Repo};
use super::app::AppSettings;
use super::config::GitHubDeployment;
use super::limits::{Unusable, Use};
use super::settings::GitHub;
use super::tokens::{permissions_in, AppTokens, Installed, Permissions, Scope, ACTIONS, WORKFLOWS};
use crate::shared::http::ApiResult;

const INSTALLED_TTL: Duration = Duration::from_secs(600);
/// Id of a stored App in the `integrations` collection, before its name.
pub(super) const STORED: &str = "github_app:";
/// What people may call the App that has no name.
pub(super) const MAIN: &str = "main";
const MAX_NAME: usize = 32;

/// The permissions an operation writes with.
pub(super) struct Needs {
    /// It cannot do without any of these.
    pub every: &'static [&'static str],
    /// Asked for if granted. When `every` is empty, one of them must be.
    pub some: &'static [&'static str],
    /// Only read, and not optional either.
    pub reads: &'static [&'static str],
}

impl Needs {
    /// Comments and labels, on issues or pull requests.
    pub const TALK: Self = Self { every: &[], some: &["issues", "pull_requests"], reads: &[] };
    /// Reviews of pull requests.
    pub const REVIEW: Self = Self { every: &["pull_requests"], some: &[], reads: &[] };
    /// New pull requests. Of a private repository GitHub knows the branches only
    /// if the token may read them, and else calls them invalid.
    pub const OPEN: Self = Self { every: &["pull_requests"], some: &[], reads: &["contents"] };
    /// Running jobs of GitHub Actions again.
    pub const ACTIONS: Self = Self { every: &[ACTIONS], some: &[], reads: &[] };
    /// Commits without workflow files.
    pub const FILES: Self = Self { every: &["contents"], some: &[], reads: &[] };
    /// Commits that may bring workflow files along.
    pub const COMMIT: Self = Self { every: &["contents"], some: &[WORKFLOWS], reads: &[] };
    /// Commits that change workflow files.
    pub const WORKFLOWS: Self = Self { every: &["contents", WORKFLOWS], some: &[], reads: &[] };

    /// What it cannot do without.
    fn least(&self) -> Permissions {
        let level = |names: &[&str], level: &str| -> Permissions {
            names.iter().map(|name| ((*name).to_owned(), level.to_owned())).collect()
        };
        let mut least = level(self.reads, "read");
        least.extend(level(self.every, "write"));
        least
    }

    /// Exactly what to ask for; the error names what is missing.
    fn of(&self, granted: &Permissions) -> Result<Permissions, String> {
        let has = |name: &&&str| granted.get(**name).is_some_and(|level| level == "write");
        let missing: Vec<_> = self.every.iter().filter(|name| !has(name)).copied().collect();
        if !missing.is_empty() {
            return Err(missing.join(": write and ") + ": write");
        }
        if let Some(unread) = self.reads.iter().find(|name| !granted.contains_key(**name)) {
            return Err(format!("{unread}: read"));
        }
        let mut asked = self.least();
        asked.extend(self.some.iter().filter(has).map(|name| ((*name).into(), "write".into())));
        if asked.is_empty() {
            return Err(self.some.join(": write or ") + ": write");
        }
        Ok(asked)
    }
}

/// The Apps used so far. Which ones there are is in the deployment's settings
/// and in the store.
pub(super) struct Apps {
    /// Of the deployment, by name.
    pub(super) deployed: BTreeMap<String, GitHubDeployment>,
    addresses: GitHubDeployment,
    used: Mutex<BTreeMap<String, Arc<AppSettings>>>,
}

/// Refuse what is not `^[a-z]([a-z0-9-]{0,30}[a-z0-9])?$`, or the main App's.
pub(super) fn check_name(name: &str) -> Result<()> {
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    let ends = name.starts_with(|c: char| c.is_ascii_lowercase()) && !name.ends_with('-');
    let valid = ends && name.len() <= MAX_NAME;
    if !valid || !name.chars().all(allowed) || name == MAIN {
        return Err(Error::Invalid(format!(
            "the name of a GitHub App has at most {MAX_NAME} lower case letters, digits and dashes, begins with a \
             letter, does not end with a dash and is not '{MAIN}'"
        )));
    }
    Ok(())
}

impl Apps {
    pub fn new(deployment: &GitHubDeployment) -> Self {
        let addresses = GitHubDeployment {
            api_url: deployment.api_url.clone(),
            web_url: deployment.web_url.clone(),
            timeout: deployment.timeout,
            ..GitHubDeployment::default()
        };
        let app = |app: &super::ExtraApp| {
            let of_app = GitHubDeployment {
                app_id: app.app_id.clone(),
                kms_key_version: app.kms_key_version.clone(),
                private_key: app.private_key.clone(),
                ..addresses.clone()
            };
            (app.name.clone(), of_app)
        };
        Self { deployed: deployment.extra_apps.iter().map(app).collect(), addresses, used: Mutex::default() }
    }
}

/// The installation on `repo` and what to ask of it.
async fn installed(tokens: &AppTokens, repo: &Repo, needs: &Needs) -> ApiResult<Result<Scope, String>> {
    let key = repo.as_str().to_lowercase();
    let known = tokens.installed.lock().unwrap_or_else(PoisonError::into_inner).get(&key).cloned();
    if let Some(found) = known.filter(|found| Instant::now() < found.until) {
        // What is missing may have been granted since.
        if let Ok(permissions) = needs.of(&found.granted) {
            return Ok(Ok(Scope::one(found.installation, repo.as_str(), &permissions)));
        }
    }
    let path = format!("/repos/{}/installation", repo.as_str());
    let view = match tokens.app_get(&path, "looking for the App's installation").await {
        Ok(view) => view,
        Err(error) if error.is(404) => return Ok(Err(format!("it is not installed on {}", repo.as_str()))),
        Err(error) if error.is(401) => return Ok(Err("GitHub refused its App ID or key".into())),
        Err(error) if error.error.is_transient() => return Err(error),
        Err(error) => return Ok(Err(error.to_string())),
    };
    if !view["suspended_at"].is_null() {
        return Ok(Err(format!("its installation on {} is suspended", repo.as_str())));
    }
    let Some(installation) = view["id"].as_u64() else {
        return Ok(Err("GitHub's answer names no installation".into()));
    };
    let granted = permissions_in(&view).unwrap_or_default();
    tokens.learn(installation, Some(granted.clone()));
    let permissions = needs.of(&granted);
    let found = Installed { installation, granted, until: Instant::now() + INSTALLED_TTL };
    tokens.installed.lock().unwrap_or_else(PoisonError::into_inner).insert(key, found);
    let lacks = |missing| format!("its installation on {} lacks the permission {missing}", repo.as_str());
    Ok(permissions.map(|p| Scope::one(installation, repo.as_str(), &p)).map_err(lacks))
}

impl GitHub {
    /// The App called `name`, whether or not it is set up.
    pub(super) fn app(&self, name: &str) -> Arc<AppSettings> {
        let mut used = self.apps.used.lock().unwrap_or_else(PoisonError::into_inner);
        let app = used.entry(name.to_owned()).or_insert_with(|| {
            let deployment = self.apps.deployed.get(name).unwrap_or(&self.apps.addresses).clone();
            Arc::new(AppSettings::new(format!("{STORED}{name}"), false, deployment, &self.deps))
        });
        Arc::clone(app)
    }

    /// What GitHub calls the App `name`, which is how its reviews are signed.
    pub(super) async fn slug_of(&self, name: &str) -> Result<String> {
        let unknown = || Error::Unavailable(format!("GitHub does not say what the App '{name}' is called; try again"));
        self.app(name).probe().await.status.app_slug.filter(|slug| !slug.is_empty()).ok_or_else(unknown)
    }

    pub(super) fn what_is_missing(&self, name: &str) -> String {
        if !self.apps.deployed.contains_key(name) {
            return "this carrier has no App of that name".into();
        }
        let variable = name.to_uppercase().replace('-', "_");
        format!("GITHUB_EXTRA_APP_{variable}_ID or its _PRIVATE_KEY / _KMS_KEY_VERSION is not set")
    }

    async fn tokens_of(&self, name: &str, api_url: &str) -> Result<Arc<AppTokens>, Error> {
        let app = self.app(name);
        let Some(config) = app.config().await? else {
            return Err(Error::Conflict(self.what_is_missing(name)));
        };
        if config.api_url != api_url {
            return Err(Error::Conflict("it belongs to another GitHub than the main App".into()));
        }
        app.tokens(&config)
    }

    /// Writes to `repo` as the App `wanted` names, or as the main one, which
    /// `main` acts for. The inner error says what a person has to set up, or
    /// which limit forbids it; the limits are only for the write that follows.
    pub(super) async fn writer(
        &self,
        wanted: Option<Use<'_>>,
        main: &Installation,
        repo: &Repo,
        needs: &Needs,
    ) -> ApiResult<Result<Installation, Unusable>> {
        let Some(wanted) = wanted else {
            let asked = match main.tokens.permissions(main.scope.installation).await {
                Some(granted) => needs.of(&granted),
                // GitHub refuses the write if it is not granted.
                None => Ok(needs.least()),
            };
            let scope = |p| Scope::one(main.scope.installation, repo.as_str(), &p);
            return Ok(asked
                .map(|permissions| Installation { scope: scope(permissions), ..main.clone() })
                .map_err(|missing| Unusable::Lacking(format!("the GitHub App lacks the permission {missing}"))));
        };
        if let Err(why) = self.permit(&wanted, main, repo).await? {
            return Ok(Err(Unusable::Limited(why)));
        }
        let name = wanted.app;
        let unusable = |why: String| Unusable::Lacking(format!("the GitHub App '{name}' cannot be used: {why}"));
        let tokens = match self.tokens_of(name, &main.tokens.rest().api_url).await {
            Ok(tokens) => tokens,
            Err(error) => return Ok(Err(unusable(error.to_string()))),
        };
        let scope = installed(&tokens, repo, needs).await?;
        Ok(scope.map(|scope| Installation { tokens, scope }).map_err(unusable))
    }
}

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_agents::model::Runner;
use carrier_agents::ports::KnownMachines;
use carrier_auth::directory::Team;
use carrier_core::ports::{LeaseStore, MaintenanceJob, Repository, SecretSource};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::Utc;
use uuid::Uuid;

use super::apply::{apply, edit, Items};
use super::auth::Secrets;
use super::git::{Session, MAX_FILES};
use super::model::{DefinitionRepo, RepoStatus, RunnerKey, SyncState};
use super::parser;
use super::target::Target;
use crate::shared::claims::Claims;
use crate::shared::secrets::Vault;
use crate::shared::signature::same_secret;

/// Most problems a status lists.
const MAX_PROBLEMS: usize = 200;

/// Settings of the deployment.
#[derive(Debug, Clone)]
pub struct ReposConfig {
    /// `API_PREFIX`, for the webhook address.
    pub api_prefix: String,
    /// `DEFINITION_REPO_GIT_TIMEOUT_S` of one git command.
    pub git_timeout: Duration,
    /// `DEFINITION_REPO_PRIVATE_HOSTS`: internal git servers.
    pub private_hosts: Vec<String>,
    /// `DEFINITION_REPO_COMMIT_EMAIL` of the commits carrier makes.
    pub commit_email: String,
    /// `WEBHOOK_SECRET`: webhook secrets are derived from it without a KMS key.
    pub webhook_secret: Option<String>,
}

/// What the repositories work with.
pub struct ReposDeps {
    /// The connected repositories.
    pub repos: Arc<dyn Repository<DefinitionRepo>>,
    /// What they bring.
    pub items: Items,
    /// To check `team_id`.
    pub teams: Arc<dyn Repository<Team>>,
    /// One sync of a repository at a time, in all processes.
    pub leases: Arc<dyn LeaseStore>,
    /// Limits how often a webhook starts a sync.
    pub claims: Claims,
    /// With `DEFINITION_REPO_SECRET_KMS_KEY` as its key, if set.
    pub vault: Vault,
    /// Backend config values that may leave carrier, for `from_config`.
    pub config_secrets: Arc<dyn SecretSource>,
}

/// The connected definition repositories.
pub struct DefinitionRepos {
    pub(super) config: ReposConfig,
    pub(super) repos: Arc<dyn Repository<DefinitionRepo>>,
    pub(super) items: Items,
    pub(super) teams: Arc<dyn Repository<Team>>,
    pub(super) claims: Claims,
    pub(super) secrets: Secrets,
    leases: Arc<dyn LeaseStore>,
}

/// The right to change one repository's items; give it back with
/// [`DefinitionRepos::unlock`].
pub(super) struct Lock {
    key: String,
    holder: String,
}

impl DefinitionRepos {
    /// Without any I/O.
    pub fn new(config: ReposConfig, deps: ReposDeps) -> Self {
        let secrets = Secrets::new(deps.vault, deps.config_secrets, config.webhook_secret.clone());
        Self {
            config,
            repos: deps.repos,
            items: deps.items,
            teams: deps.teams,
            claims: deps.claims,
            secrets,
            leases: deps.leases,
        }
    }

    pub(super) async fn find(&self, id: &str) -> Result<DefinitionRepo> {
        let repo = self.repos.get(id).await?;
        repo.ok_or_else(|| Error::NotFound(format!("definition repository '{id}' not found")))
    }

    /// `None` while a sync or an edit is in progress.
    pub(super) async fn lock(&self, id: &str) -> Result<Option<Lock>> {
        let lock = Lock { key: format!("definition_repo:{id}"), holder: Uuid::new_v4().simple().to_string() };
        // Longer than all git commands of a sync take.
        let ttl = self.config.git_timeout * 3 + Duration::from_secs(60);
        if self.leases.acquire(&lock.key, &lock.holder, 1, ttl, Utc::now()).await? {
            return Ok(Some(lock));
        }
        self.unlock(lock).await;
        Ok(None)
    }

    pub(super) async fn unlock(&self, lock: Lock) {
        if let Err(error) = self.leases.release(&lock.key, &lock.holder).await {
            tracing::warn!(lease = lock.key, %error, "lease not released; it ends by itself");
        }
    }

    pub(super) async fn open(&self, repo: &DefinitionRepo) -> Result<Session> {
        let target = Target::parse(&repo.url)?;
        let pinned = target.resolve(&self.config.private_hosts).await?;
        let credentials = self.secrets.credentials(repo).await?;
        Session::open(target, credentials, pinned, self.config.git_timeout).await
    }

    async fn record(&self, id: &str, status: &RepoStatus, runner_keys: Option<Vec<RunnerKey>>) -> Result<()> {
        let recorded = edit(&*self.repos, id, |repo| {
            repo.status.clone_from(status);
            if let Some(keys) = &runner_keys {
                repo.runner_keys.clone_from(keys);
            }
        });
        recorded.await.map(drop)
    }

    /// Fetch and apply; the new status. Unless `force`d, a commit that is
    /// applied already is left alone. While another sync runs, nothing happens.
    pub(super) async fn sync(&self, id: &str, force: bool) -> Result<RepoStatus> {
        let before = self.find(id).await?;
        let Some(lock) = self.lock(id).await? else { return Ok(before.status) };
        let status = self.sync_locked(id, force).await;
        self.unlock(lock).await;
        status
    }

    async fn sync_locked(&self, id: &str, force: bool) -> Result<RepoStatus> {
        // Settings changed from here on are newer than this sync.
        let started = Utc::now();
        let repo = self.find(id).await?;
        self.record(id, &RepoStatus { state: SyncState::Syncing, ..repo.status.clone() }, None).await?;
        let (status, keys) = match self.pull(&repo, force).await {
            Ok(Some((status, keys))) => (status, Some(keys)),
            Ok(None) => (repo.status, None),
            Err(error) => {
                tracing::warn!(repository = id, %error, "definition repository not synced");
                let error = match error {
                    Error::Internal(_) => "internal error; see carrier's log".to_owned(),
                    other => other.to_string(),
                };
                (RepoStatus { state: SyncState::Error, error: Some(error), ..repo.status }, None)
            }
        };
        let status = RepoStatus { synced_at: Some(started), ..status };
        self.record(id, &status, keys).await?;
        Ok(status)
    }

    /// `None` when there is nothing new.
    async fn pull(&self, repo: &DefinitionRepo, force: bool) -> Result<Option<(RepoStatus, Vec<RunnerKey>)>> {
        let session = self.open(repo).await?;
        let commit = session.fetch(&repo.git_ref).await?;
        let last = &repo.status;
        let settings_applied = last.synced_at.is_some_and(|at| repo.updated_at.is_none_or(|updated| updated <= at));
        let applied = last.state == SyncState::Ok && last.commit.as_ref() == Some(&commit);
        if !force && applied && settings_applied {
            return Ok(None);
        }
        let (files, unread) = session.snapshot(&commit, &repo.path, &parser::SUFFIXES, MAX_FILES).await?;
        let mut parsed = parser::parse(repo, &files);
        parsed.problems.splice(..0, unread);
        let mut outcome = apply(repo, &commit, parsed, &self.items).await?;
        if !outcome.changed.is_empty() {
            let changed = &outcome.changed[..outcome.changed.len().min(50)];
            tracing::info!(repository = repo.id, commit, ?changed, "definition repository synced");
        }
        outcome.problems.truncate(MAX_PROBLEMS);
        let status = RepoStatus {
            state: SyncState::Ok,
            commit: Some(commit),
            synced_at: None,
            error: None,
            counts: outcome.counts,
            problems: outcome.problems,
        };
        Ok(Some((status, outcome.runner_keys)))
    }

    /// Sync every repository that is due.
    pub(super) async fn sync_due(&self) -> Result<Value> {
        let (now, mut synced, mut failed) = (Utc::now(), Vec::new(), Object::new());
        for repo in self.repos.list().await? {
            let age = repo.status.synced_at.map(|at| (now - at).num_seconds());
            let due = age.is_none_or(|age| age >= i64::try_from(repo.poll_interval_s).unwrap_or(i64::MAX));
            if !(repo.enabled && due) {
                continue;
            }
            // One that is broken does not hold up the others.
            let error = match self.sync(&repo.id, false).await {
                Ok(status) => status.error.filter(|_| status.state == SyncState::Error),
                Err(error) => Some(error.to_string()),
            };
            match error {
                None => synced.push(repo.id),
                Some(error) => drop(failed.insert(repo.id, json!(error))),
            }
        }
        Ok(json!({"synced": synced, "failed": failed}))
    }

    /// The enabled, trusted repository that lets in the device key.
    async fn runner_key(&self, thumbprint: &str) -> Result<Option<(DefinitionRepo, RunnerKey)>> {
        let trusted = self.repos.list().await?.into_iter().filter(|repo| repo.enabled && repo.trusted);
        for repo in trusted {
            if let Some(key) = repo.runner_keys.iter().find(|key| same_secret(&key.thumbprint, thumbprint)).cloned() {
                return Ok(Some((repo, key)));
            }
        }
        Ok(None)
    }
}

#[async_trait]
impl KnownMachines for DefinitionRepos {
    async fn find(&self, thumbprint: &str) -> Result<Option<Runner>> {
        let Some((repo, key)) = self.runner_key(thumbprint).await? else { return Ok(None) };
        let commit = repo.status.commit.as_deref().unwrap_or_default();
        // From JSON for the defaults a stored document gets.
        let mut runner: Runner = serde_json::from_value(json!({"id": key.runner_id})).map_err(Error::internal)?;
        runner.source = Some(repo.source(&key.path, commit, &key.blob));
        runner.ownership = repo.ownership();
        runner.approved_by = Some(format!("repo:{}", repo.id));
        runner.approved_by_name = Some(format!("repository {}", repo.title()));
        runner.name = key.name;
        runner.labels = key.labels;
        runner.agent_concurrency = key.agent_concurrency;
        Ok(Some(runner))
    }
}

/// `definition_repos.sync`: fetches the repositories that are due.
pub struct SyncReposJob {
    repos: Arc<DefinitionRepos>,
}

impl SyncReposJob {
    /// A job over `repos`.
    pub fn new(repos: Arc<DefinitionRepos>) -> Self {
        Self { repos }
    }
}

#[async_trait]
impl MaintenanceJob for SyncReposJob {
    fn name(&self) -> &'static str {
        "definition_repos.sync"
    }

    fn description(&self) -> &'static str {
        "Fetch the definition repositories whose poll interval is over and apply what changed"
    }

    async fn run(&self, _: Object) -> Result<Value> {
        self.repos.sync_due().await
    }
}

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_agents::model::Runner;
use carrier_agents::ports::KnownMachines;
use carrier_auth::directory::Team;
use carrier_core::model::{Ownership, ResourceKind, Visibility};
use carrier_core::ports::{LeaseStore, MaintenanceJob, Repository, SecretSource};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::apply::{apply, edit, Items};
use super::auth::Secrets;
use super::exchange::forget;
use super::git::{Limits, Session};
use super::model::{DefinitionRepo, RepoMode, RepoStatus, RunnerKey, SyncState};
use super::parser::{self, Origin};
use super::record::{split, ItemChange, ItemRecord};
use super::target::Target;
use crate::github::GitHub;
use crate::shared::claims::Claims;
use crate::shared::secrets::Vault;
use crate::shared::signature::same_secret;

/// Most problems a status lists.
pub(super) const MAX_PROBLEMS: usize = 200;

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
    /// The version of each item git has.
    pub records: Arc<dyn Repository<ItemRecord>>,
    /// Who changed what git does not have yet.
    pub changes: Arc<dyn Repository<ItemChange>>,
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
    /// For repositories carrier reaches as its GitHub App.
    pub github: Option<Arc<GitHub>>,
}

/// The connected definition repositories.
pub struct DefinitionRepos {
    pub(super) config: ReposConfig,
    pub(super) repos: Arc<dyn Repository<DefinitionRepo>>,
    pub(super) records: Arc<dyn Repository<ItemRecord>>,
    pub(super) changes: Arc<dyn Repository<ItemChange>>,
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
        let secrets = Secrets::new(deps.vault, deps.config_secrets, config.webhook_secret.clone(), deps.github);
        Self {
            config,
            repos: deps.repos,
            records: deps.records,
            changes: deps.changes,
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

    /// Sync if there are changes git was not told of. False while another sync
    /// runs.
    pub(super) async fn export_news(&self, id: &str) -> Result<bool> {
        let of_repo = [("repo_id".to_owned(), json!(id))].into_iter().collect();
        if self.changes.find(of_repo).await?.is_empty() {
            return Ok(true);
        }
        let Some(lock) = self.lock(id).await? else { return Ok(false) };
        let done = self.sync_locked(id, false).await;
        self.unlock(lock).await;
        done.map(|_| true)
    }

    async fn sync_locked(&self, id: &str, force: bool) -> Result<RepoStatus> {
        // Settings changed from here on are newer than this sync.
        let started = Utc::now();
        let repo = self.find(id).await?;
        self.record(id, &RepoStatus { state: SyncState::Syncing, ..repo.status.clone() }, None).await?;
        if repo.mode.exports() {
            return self.exchange_locked(&repo, started).await;
        }
        let (status, keys) = match self.pull(&repo, force).await {
            Ok(Some((status, keys))) => (status, Some(keys)),
            Ok(None) => (repo.status, None),
            Err(error) => (RepoStatus { state: SyncState::Error, error: Some(shown(id, &error)), ..repo.status }, None),
        };
        let status = RepoStatus { synced_at: Some(started), ..status };
        self.record(id, &status, keys).await?;
        Ok(status)
    }

    /// The sync of a repository that takes items from carrier.
    async fn exchange_locked(&self, repo: &DefinitionRepo, started: DateTime<Utc>) -> Result<RepoStatus> {
        let mut status = repo.status.clone();
        let keys = match self.exchange(repo, &mut status).await {
            Ok(keys) => {
                (status.state, status.error) = (SyncState::Ok, None);
                Some(keys)
            }
            Err(error) => {
                (status.state, status.error) = (SyncState::Error, Some(shown(&repo.id, &error)));
                None
            }
        };
        status.synced_at = Some(started);
        self.record(&repo.id, &status, keys.clone()).await?;
        if keys.is_some() && !repo.confirmed_deletions.is_empty() {
            let done = &repo.confirmed_deletions;
            edit(&*self.repos, &repo.id, |repo| repo.confirmed_deletions.retain(|key| !done.contains(key))).await?;
        }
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
        let (files, unread) = session.snapshot(&commit, &repo.path, &parser::SUFFIXES, Limits::SHARED).await?;
        let mut parsed = parser::parse(repo, &files, &Origin::default());
        parsed.problems.splice(..0, unread);
        self.adopt_backup(repo, &commit).await?;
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
            ..RepoStatus::default()
        };
        Ok(Some((status, outcome.runner_keys)))
    }

    /// Items of a repository that took them from carrier until now, and is to be
    /// right about them from now on. One that would be seen by more people than
    /// before is left alone, and reported as taken.
    async fn adopt_backup(&self, repo: &DefinitionRepo, commit: &str) -> Result<()> {
        let of_repo: Object = [("repo_id".to_owned(), json!(repo.id))].into_iter().collect();
        if self.records.find(of_repo).await?.is_empty() {
            return Ok(());
        }
        let was = |mode| DefinitionRepo { mode, visibility: Visibility::Public, ..repo.clone() };
        for mode in [RepoMode::Backup, RepoMode::Both] {
            let side = self.side(&was(mode)).await?;
            for (key, item) in side.items.iter().filter(|(key, _)| !side.is_pending(key)) {
                let blob = side.records.get(key).and_then(|record| record.blob.clone());
                let wider = self.ownership(key).await?.is_none_or(|own| {
                    let theirs = repo.ownership();
                    own.visibility == Visibility::Team
                        && (theirs.visibility, &theirs.team_id) != (Visibility::Team, &own.team_id)
                });
                if let (Some(blob), false) = (blob, wider) {
                    self.mark(key, Some(&repo.source(&item.path, commit, &blob))).await?;
                }
            }
        }
        forget(self, &repo.id).await
    }

    async fn ownership(&self, key: &str) -> Result<Option<Ownership>> {
        let (kind, id) = split(key);
        let kinds = [ResourceKind::Agent, ResourceKind::Script, ResourceKind::Workflow];
        let Some(kind) = kinds.into_iter().find(|known| known.label() == kind) else { return Ok(None) };
        Ok(self.items.catalog.get(kind, id).await?.map(|item| item.ownership))
    }

    /// Whether somebody changed an item the repository has not heard of.
    async fn has_news(&self, repo: &DefinitionRepo) -> Result<bool> {
        if !repo.mode.exports() {
            return Ok(false);
        }
        let failed = repo.status.state == SyncState::Error && repo.status.pending > 0;
        let of_repo = [("repo_id".to_owned(), json!(repo.id))].into_iter().collect();
        let made = self.changes.find(of_repo).await?;
        Ok(failed || made.iter().any(|change| change.at > repo.status.synced_at))
    }

    /// Sync every repository that is due.
    pub(super) async fn sync_due(&self) -> Result<Value> {
        let (now, mut synced, mut failed) = (Utc::now(), Vec::new(), Object::new());
        for repo in self.repos.list().await? {
            let age = repo.status.synced_at.map(|at| (now - at).num_seconds());
            let due = age.is_none_or(|age| age >= i64::try_from(repo.poll_interval_s).unwrap_or(i64::MAX));
            if !(repo.enabled && (due || self.has_news(&repo).await?)) {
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

/// An error as administrators see it.
fn shown(id: &str, error: &Error) -> String {
    tracing::warn!(repository = id, %error, "definition repository not synced");
    match error {
        Error::Internal(_) => "internal error; see carrier's log".to_owned(),
        other => other.to_string(),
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

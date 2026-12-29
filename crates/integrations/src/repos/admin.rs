//! What administrators do with repositories, and their webhooks.

use std::sync::Arc;
use std::time::Duration;

use carrier_auth::visibility::require_super_admin;
use carrier_core::model::{Caller, Visibility};
use carrier_core::{Error, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::apply::{edit, remove_all};
use super::auth::{check_id, RepoInput, WebhookProof};
use super::exchange::forget;
use super::model::{AuthKind, DefinitionRepo, RepoMode, RepoSecret, RepoStatus, SourceOfTruth};
use super::service::DefinitionRepos;
use super::target::Target;

/// Shortest time between two syncs a webhook starts.
const WEBHOOK_INTERVAL: Duration = Duration::from_secs(10);

/// How a secret is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldAs {
    /// KMS ciphertext.
    Encrypted,
    /// A reference to the secret store.
    SecretRef,
    /// The name of a backend config value.
    FromConfig,
}

impl HeldAs {
    fn of(secret: Option<&RepoSecret>) -> Option<Self> {
        let secret = secret?;
        if !secret.from_config.is_empty() {
            Some(Self::FromConfig)
        } else if !secret.stored.secret_ref.is_empty() {
            Some(Self::SecretRef)
        } else {
            (!secret.stored.secret_enc.is_empty()).then_some(Self::Encrypted)
        }
    }
}

/// Credentials without their secrets.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuthView {
    /// How carrier authenticates.
    pub kind: AuthKind,
    /// For a token.
    pub username: Option<String>,
    /// Host keys; not secret.
    pub known_hosts: Option<String>,
    /// Whether there is a token.
    pub token_set: bool,
    /// How it is held.
    pub token_kind: Option<HeldAs>,
    /// Whether there is a deploy key.
    pub private_key_set: bool,
    /// How it is held.
    pub private_key_kind: Option<HeldAs>,
}

/// A machine a repository lists.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunnerView {
    /// Its name.
    pub name: String,
    /// The id it has or gets.
    pub runner_id: String,
    /// Of its device key.
    pub thumbprint: String,
}

/// A repository as the API shows it. Secrets only appear as set or not.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RepoView {
    /// Its id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Where it is.
    pub url: String,
    /// Branch, tag or commit.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// Folder with the definitions.
    pub path: String,
    /// Who is right.
    pub source_of_truth: SourceOfTruth,
    /// The same in detail.
    pub mode: RepoMode,
    /// Of every item.
    pub visibility: Visibility,
    /// With visibility `team`.
    pub team_id: Option<String>,
    /// With visibility `private`.
    pub owner_id: Option<String>,
    /// Display name of the owner.
    pub owner_name: Option<String>,
    /// May bring what executes code.
    pub trusted: bool,
    /// Delete items whose file is gone.
    pub prune: bool,
    /// Synced at all.
    pub enabled: bool,
    /// Longest time between two fetches.
    pub poll_interval_s: u64,
    /// Credentials.
    pub auth: AuthView,
    /// Path for push notifications.
    pub webhook_url: String,
    /// Whether they are accepted.
    pub webhook_secret_set: bool,
    /// Outcome of the last sync.
    pub status: RepoStatus,
    /// Machines it lets in.
    pub runners: Vec<RunnerView>,
    /// The admin who added it.
    pub created_by: Option<String>,
    /// When it was added.
    pub created_at: Option<DateTime<Utc>>,
    /// When its settings changed.
    pub updated_at: Option<DateTime<Utc>>,
}

/// Answer to a new repository; the only time its webhook secret is shown.
#[derive(Debug, Clone, Serialize)]
pub struct CreatedRepo {
    /// The repository.
    #[serde(flatten)]
    pub repo: RepoView,
    /// `None` when webhooks cannot be used.
    pub webhook_secret: Option<String>,
}

/// A new webhook secret, shown once.
#[derive(Debug, Clone, Serialize)]
pub struct WebhookSecret {
    /// Path for push notifications.
    pub webhook_url: String,
    /// The secret.
    pub webhook_secret: String,
}

/// Answer to a deletion.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeletedRepo {
    /// Its id.
    pub deleted: String,
    /// `kind:id:deleted` or `kind:id:detached`.
    pub items: Vec<String>,
}

/// Answer to a push notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WebhookAccepted {
    /// Always true.
    pub accepted: bool,
    /// Whether it started a sync.
    pub sync: bool,
}

fn authorize(caller: &Caller) -> Result<()> {
    require_super_admin(caller, "manage definition repositories")
}

impl DefinitionRepos {
    fn webhook_url(&self, id: &str) -> String {
        format!("{}/webhooks/definition-repos/{id}", self.config.api_prefix)
    }

    fn view(&self, repo: DefinitionRepo) -> RepoView {
        let auth = repo.auth;
        let (token_kind, private_key_kind) = (HeldAs::of(auth.token.as_ref()), HeldAs::of(auth.private_key.as_ref()));
        let runner = |key: super::model::RunnerKey| RunnerView {
            name: key.name,
            runner_id: key.runner_id,
            thumbprint: key.thumbprint,
        };
        RepoView {
            webhook_url: self.webhook_url(&repo.id),
            id: repo.id,
            name: repo.name,
            url: repo.url,
            git_ref: repo.git_ref,
            path: repo.path,
            source_of_truth: repo.mode.source_of_truth(),
            mode: repo.mode,
            visibility: repo.visibility,
            team_id: repo.team_id,
            owner_id: repo.owner_id,
            owner_name: repo.owner_name,
            trusted: repo.trusted,
            prune: repo.prune,
            enabled: repo.enabled,
            poll_interval_s: repo.poll_interval_s,
            auth: AuthView {
                kind: auth.kind,
                username: auth.username,
                known_hosts: auth.known_hosts,
                token_set: token_kind.is_some(),
                token_kind,
                private_key_set: private_key_kind.is_some(),
                private_key_kind,
            },
            webhook_secret_set: repo.webhook_secret.is_some(),
            status: repo.status,
            runners: repo.runner_keys.into_iter().map(runner).collect(),
            created_by: repo.created_by,
            created_at: repo.created_at,
            updated_at: repo.updated_at,
        }
    }

    /// Every repository.
    pub async fn list(&self, caller: &Caller) -> Result<Vec<RepoView>> {
        authorize(caller)?;
        Ok(self.repos.list().await?.into_iter().map(|repo| self.view(repo)).collect())
    }

    /// One repository.
    pub async fn get(&self, caller: &Caller, id: &str) -> Result<RepoView> {
        authorize(caller)?;
        Ok(self.view(self.find(id).await?))
    }

    /// Connect a repository and start its first sync.
    pub async fn create(self: &Arc<Self>, caller: &Caller, input: RepoInput) -> Result<CreatedRepo> {
        let (repo, webhook_secret) = self.add(caller, input).await?;
        if repo.enabled {
            self.sync_in_background(&repo.id, true);
        }
        Ok(CreatedRepo { repo: self.view(repo), webhook_secret })
    }

    /// Change the settings and sync with them.
    pub async fn update(self: &Arc<Self>, caller: &Caller, id: &str, input: RepoInput) -> Result<RepoView> {
        let repo = self.change(caller, id, input).await?;
        if repo.enabled {
            self.sync_in_background(id, true);
        }
        Ok(self.view(repo))
    }

    /// Should carrier stop meanwhile, `definition_repos.sync` does it later.
    pub(super) fn sync_in_background(self: &Arc<Self>, id: &str, force: bool) {
        let (repos, id) = (Arc::clone(self), id.to_owned());
        tokio::spawn(async move {
            if let Err(error) = repos.sync(&id, force).await {
                tracing::warn!(repository = id, %error, "definition repository not synced");
            }
        });
    }

    /// Bring a change to git. A sync that is going on may have read the item
    /// before it changed, so this waits for its end; the poll does the rest.
    pub(super) fn export_soon(self: &Arc<Self>, id: String) {
        const TRIES: u32 = 30;
        let repos = Arc::clone(self);
        tokio::spawn(async move {
            for _ in 0..TRIES {
                match repos.export_news(&id).await {
                    Ok(true) => return,
                    Ok(false) => tokio::time::sleep(std::time::Duration::from_secs(1)).await,
                    Err(error) => {
                        tracing::warn!(repository = id, %error, "a change is not in its repository yet");
                        return;
                    }
                }
            }
        });
    }

    async fn check_team(&self, input: &RepoInput) -> Result<()> {
        let team = input.team_id.as_deref().filter(|_| input.visibility == Visibility::Team);
        match team {
            Some(id) if self.teams.get(id).await?.is_none() => Err(Error::Invalid(format!("team '{id}' not found"))),
            _ => Ok(()),
        }
    }

    pub(super) async fn add(&self, caller: &Caller, input: RepoInput) -> Result<(DefinitionRepo, Option<String>)> {
        authorize(caller)?;
        let id = input.id.clone().filter(|id| !id.is_empty());
        let id = id.ok_or_else(|| Error::Invalid("id is required".into()))?;
        check_id(&id)?;
        let (input, target) = input.checked()?;
        self.check_team(&input).await?;
        let mode = input.chosen_mode();
        let creator = caller.subject();
        let creator_id = creator.map(|subject| subject.id.clone());
        let (mut owner_id, mut owner_name) = (None, None);
        if input.visibility == Visibility::Private {
            owner_id = input.owner_id.filter(|owner| !owner.is_empty()).or_else(|| creator_id.clone());
            if owner_id.is_none() {
                let message = "visibility 'private' needs owner_id (no signed-in user to default to)";
                return Err(Error::Invalid(message.into()));
            }
            owner_name = creator.filter(|_| owner_id == creator_id).and_then(|subject| subject.name.clone());
        }
        let auth = self.secrets.auth(&id, &input.auth, &target, None).await?;
        let (webhook_secret, shown) = self.secrets.new_webhook_secret(&id, &target).await?.unzip();
        let now = Some(Utc::now());
        let repo = DefinitionRepo {
            name: if input.name.is_empty() { id.clone() } else { input.name },
            id,
            url: input.url,
            git_ref: input.git_ref,
            path: input.path,
            mode,
            visibility: input.visibility,
            team_id: input.team_id.filter(|_| input.visibility == Visibility::Team),
            owner_id,
            owner_name,
            trusted: input.trusted,
            prune: input.prune,
            enabled: input.enabled,
            poll_interval_s: input.poll_interval_s,
            auth,
            webhook_secret,
            status: RepoStatus::default(),
            runner_keys: Vec::new(),
            confirmed_deletions: Vec::new(),
            created_by: creator_id,
            created_at: now,
            updated_at: now,
            revision: None,
        };
        self.repos.insert(&repo).await.map_err(|error| match error {
            Error::Conflict(_) => Error::Conflict(format!("definition repository '{}' already exists", repo.id)),
            other => other,
        })?;
        tracing::info!(repository = repo.id, url = repo.url, trusted = repo.trusted, "definition repository added");
        Ok((repo, shown))
    }

    pub(super) async fn change(&self, caller: &Caller, id: &str, input: RepoInput) -> Result<DefinitionRepo> {
        authorize(caller)?;
        let current = self.find(id).await?;
        let (input, target) = input.checked()?;
        self.check_team(&input).await?;
        let mode = input.chosen_mode();
        let old = Target::parse(&current.url)?;
        let auth = self.secrets.auth(id, &input.auth, &target, Some((&current.auth, &old))).await?;
        let private = input.visibility == Visibility::Private;
        let given_owner = input.owner_id.filter(|owner| !owner.is_empty());
        let owner_id = given_owner.or_else(|| current.owner_id.clone()).filter(|_| private);
        if private && owner_id.is_none() {
            return Err(Error::Invalid("visibility 'private' needs owner_id".into()));
        }
        let owner_name = current.owner_name.filter(|_| owner_id.is_some() && owner_id == current.owner_id);
        let team_id = input.team_id.filter(|_| input.visibility == Visibility::Team);
        let changed = edit(&*self.repos, id, |repo| {
            if !input.name.is_empty() {
                repo.name.clone_from(&input.name);
            }
            repo.url.clone_from(&input.url);
            repo.git_ref.clone_from(&input.git_ref);
            repo.path.clone_from(&input.path);
            repo.mode = mode;
            repo.visibility = input.visibility;
            repo.team_id.clone_from(&team_id);
            repo.owner_id.clone_from(&owner_id);
            repo.owner_name.clone_from(&owner_name);
            repo.trusted = input.trusted;
            repo.prune = input.prune;
            repo.enabled = input.enabled;
            repo.poll_interval_s = input.poll_interval_s;
            repo.auth.clone_from(&auth);
            repo.updated_at = Some(Utc::now());
            if old.host != target.host {
                // Its ciphertext is bound to the old host; rotating makes a new one.
                repo.webhook_secret = repo.webhook_secret.take().filter(|s| s.stored.secret_enc.is_empty());
            }
        });
        changed.await?.ok_or_else(|| Error::NotFound(format!("definition repository '{id}' not found")))
    }

    /// Fetch and apply now. A failure is in the status.
    pub async fn sync_now(&self, caller: &Caller, id: &str) -> Result<RepoView> {
        authorize(caller)?;
        self.sync(id, true).await?;
        self.get(caller, id).await
    }

    /// Replace the webhook secret.
    pub async fn rotate_webhook_secret(&self, caller: &Caller, id: &str) -> Result<WebhookSecret> {
        authorize(caller)?;
        let repo = self.find(id).await?;
        let Some((stored, webhook_secret)) = self.secrets.new_webhook_secret(id, &Target::parse(&repo.url)?).await?
        else {
            return Err(Error::Conflict(
                "webhooks need a key to encrypt secrets with (DEFINITION_REPO_SECRET_KMS_KEY / \
                 INTEGRATION_SECRET_KMS_KEY / INTEGRATION_SECRET_LOCAL_KEY) or WEBHOOK_SECRET to be configured"
                    .into(),
            ));
        };
        edit(&*self.repos, id, |repo| repo.webhook_secret = Some(stored.clone())).await?;
        Ok(WebhookSecret { webhook_url: self.webhook_url(id), webhook_secret })
    }

    /// Disconnect a repository. Its items are deleted, or stay as ordinary ones
    /// with `keep_items`.
    pub async fn delete(&self, caller: &Caller, id: &str, keep_items: bool) -> Result<DeletedRepo> {
        authorize(caller)?;
        let repo = self.find(id).await?;
        let Some(lock) = self.lock(id).await? else {
            return Err(Error::Conflict("the repository is syncing; try again in a moment".into()));
        };
        let removed = async {
            let items = remove_all(&repo, &self.items, keep_items).await?;
            forget(self, id).await?;
            self.repos.delete(id).await?;
            Ok(items)
        };
        let removed: Result<_> = removed.await;
        self.unlock(lock).await;
        let items = removed?;
        tracing::info!(repository = id, items = items.len(), keep_items, "definition repository removed");
        Ok(DeletedRepo { deleted: id.to_owned(), items })
    }

    /// A push notification. It only starts a fetch, so nothing in `body` is
    /// used. Unknown repositories and bad signatures get the same answer.
    pub async fn webhook(self: &Arc<Self>, id: &str, proof: &WebhookProof, body: &[u8]) -> Result<WebhookAccepted> {
        let sync = self.verify_webhook(id, proof, body).await?;
        if sync {
            self.sync_in_background(id, false);
        }
        Ok(WebhookAccepted { accepted: true, sync })
    }

    /// Whether to sync.
    pub(super) async fn verify_webhook(&self, id: &str, proof: &WebhookProof, body: &[u8]) -> Result<bool> {
        let refused = || Error::Unauthorized("invalid webhook signature".into());
        let repo = self.repos.get(id).await?.ok_or_else(refused)?;
        let secret = self.secrets.webhook_secret(&repo).await?;
        if !secret.is_some_and(|secret| proof.proves(&secret, body)) {
            return Err(refused());
        }
        Ok(repo.enabled && self.claims.claim(&format!("webhook:{id}"), WEBHOOK_INTERVAL).await?)
    }
}

//! The GitHub integration: settings, secrets, tokens and the connection test.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use carrier_core::ports::{KeyValueStore, Repository};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::gcp::GcpClient;
use carrier_net::jws::{self, RsaSigner};
use serde::Serialize;

use super::api::{AppApi, Installation, Rest};
use super::installations::GitHubInstallation;
use super::policy::GitHubPolicy;
use super::tokens::{AppKey, AppTokens, Permissions};
use super::NAMESPACE;
use crate::shared::cache::Cached;
use crate::shared::claims::Claims;
use crate::shared::http::{ApiError, Status};
use crate::shared::json::first_text;
use crate::shared::secrets::{SecretInput, Vault};
use crate::shared::settings::{
    Clients, IntegrationDoc, Overrides, SecretEdit, SettingsView, Source, CONFIG_TTL, STATUS_TTL,
};
use crate::shared::signature;

pub(super) use super::config::{github_url, GitHubConfig, DEFAULT_API_URL, DEFAULT_WEB_URL, SECRETS};
pub use super::config::{GitHubDeployment, GitHubSettingsRequest, PlainSettings};

/// What [`GitHub`] is built from.
pub struct GitHubDeps {
    /// The `integrations` collection; `None`: settings cannot be changed.
    pub settings: Option<Arc<dyn Repository<IntegrationDoc>>>,
    /// Connected installations.
    pub installations: Arc<dyn Repository<GitHubInstallation>>,
    /// Claims and cursors.
    pub claims: Arc<dyn KeyValueStore>,
    /// Protects typed-in secrets (with `GITHUB_SECRET_KMS_KEY`, if set).
    pub vault: Vault,
    /// HTTP clients.
    pub clients: Clients,
    /// Signs for an App whose key is in Cloud KMS.
    pub gcp: Option<GcpClient>,
}

/// The settings page of the GitHub integration.
#[derive(Debug, Clone, Serialize)]
pub struct GitHubView {
    /// Plain settings, defaults filled in.
    #[serde(flatten)]
    pub plain: PlainSettings,
    /// URL to register as the App's webhook.
    pub webhook_url: String,
    /// URL to register as the App's setup URL.
    pub setup_url: String,
    /// Whether the install link can be made.
    pub can_install: bool,
    /// Whether the one-click App creation can store the key it is handed.
    pub can_create_app: bool,
}

/// Result of the connection test.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GitHubStatus {
    /// Whether carrier can act as the App.
    #[serde(flatten)]
    pub status: Status,
    /// The slug GitHub reports, when it answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_slug: Option<String>,
}

impl From<Status> for GitHubStatus {
    fn from(status: Status) -> Self {
        Self { status, app_slug: None }
    }
}

type KeyedTokens = Option<(GitHubConfig, Arc<AppTokens>)>;

/// The GitHub App integration.
pub struct GitHub {
    pub(super) deployment: GitHubDeployment,
    pub(super) deps: GitHubDeps,
    pub(super) overrides: Overrides,
    policy: Overrides,
    pub(super) claims: Claims,
    config: Cached<Option<Arc<GitHubConfig>>>,
    status: Cached<GitHubStatus>,
    tokens: Mutex<KeyedTokens>,
}

impl GitHub {
    /// An integration; nothing is contacted yet.
    pub fn new(deployment: GitHubDeployment, deps: GitHubDeps) -> Self {
        Self {
            overrides: Overrides::new("github", deps.settings.clone(), deps.vault.clone()),
            policy: Overrides::new("github_policy", deps.settings.clone(), deps.vault.clone()),
            claims: Claims::new(Arc::clone(&deps.claims), NAMESPACE),
            config: Cached::new(CONFIG_TTL),
            status: Cached::new(STATUS_TTL),
            tokens: Mutex::default(),
            deployment,
            deps,
        }
    }

    pub(super) async fn invalidate(&self) {
        self.config.clear().await;
        self.status.clear().await;
    }

    /// The settings in effect; `None` when GitHub is not set up. A stored
    /// override that cannot be used is an error, never the deployment's App.
    pub(super) async fn config(&self) -> Result<Option<Arc<GitHubConfig>>> {
        self.config.get(|| self.resolve()).await
    }

    async fn resolve(&self) -> Result<Option<Arc<GitHubConfig>>> {
        if let Some(doc) = self.overrides.load().await?.filter(|d| !d.text("app_id").is_empty()) {
            let plain = PlainSettings::of(&doc).with_urls()?;
            let mut secrets = [const { String::new() }; 3];
            for (secret, field) in secrets.iter_mut().zip(SECRETS) {
                *secret = self.overrides.codec().reveal(field, &doc.secret(field), &plain.api_url).await?;
            }
            return Ok(Some(Arc::new(GitHubConfig::new(Source::Ui, plain, secrets))));
        }
        if !self.deployment.configured() {
            return Ok(None);
        }
        let secrets = SECRETS.map(|f| self.deployment.secret(f).to_owned());
        Ok(Some(Arc::new(GitHubConfig::new(Source::Env, self.deployment.plain().with_urls()?, secrets))))
    }

    pub(super) async fn require(&self) -> Result<Arc<GitHubConfig>> {
        let config = self.config().await?;
        config.ok_or_else(|| Error::Conflict("GitHub is not configured on this carrier".into()))
    }

    pub(super) fn rest(&self, source: Source, api_url: &str) -> Rest {
        let timeout = if self.deployment.timeout.is_zero() { Duration::from_secs(15) } else { self.deployment.timeout };
        Rest { http: self.deps.clients.of(source).clone(), api_url: api_url.to_owned(), timeout }
    }

    /// One token source per App key, so tokens stay cached across calls.
    pub(super) fn tokens(&self, config: &GitHubConfig) -> Result<Arc<AppTokens>> {
        let mut slot = self.tokens.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, tokens)) = slot.as_ref().filter(|(known, _)| known == config) {
            return Ok(Arc::clone(tokens));
        }
        let key = if !config.kms_key_version.is_empty() {
            let gcp = self.deps.gcp.clone().ok_or_else(|| {
                Error::Unavailable("the GitHub App key is in Cloud KMS, which this carrier cannot reach".into())
            })?;
            AppKey::Kms { version: config.kms_key_version.clone(), gcp }
        } else if !config.private_key.is_empty() {
            AppKey::Pem(RsaSigner::from_pem(&config.private_key)?)
        } else {
            return Err(Error::Conflict("the GitHub App needs a KMS key version or a private key".into()));
        };
        let tokens = Arc::new(AppTokens::new(config.app_id.clone(), key, self.rest(config.source, &config.api_url)));
        *slot = Some((config.clone(), Arc::clone(&tokens)));
        Ok(tokens)
    }

    /// Actions in a connected installation that is not suspended.
    pub async fn client(&self, installation: u64) -> Result<Installation> {
        let config = self.require().await?;
        let refuse = |why: &str| Err(Error::Conflict(format!("installation {installation} is {why}")));
        match self.installation(installation).await? {
            None => refuse("not connected to carrier"),
            Some(i) if i.details.suspended => refuse("suspended"),
            Some(_) => Ok(Installation {
                tokens: self.tokens(&config)?,
                id: installation,
                repositories: Vec::new(),
                permissions: Permissions::new(),
            }),
        }
    }

    /// Actions with a token that is limited as an agent's is
    /// ([`Self::installation_token`]).
    pub(super) async fn narrowed(&self, repositories: &[String], permissions: &Permissions) -> Result<Installation> {
        let config = self.require().await?;
        Ok(Installation {
            tokens: self.tokens(&config)?,
            id: self.select_installation(&config, repositories).await?,
            repositories: repositories.to_vec(),
            permissions: permissions.clone(),
        })
    }

    /// Actions in the installation an event names, else in the one that serves
    /// `repository`.
    pub async fn client_for(&self, installation: &str, repository: &str) -> Result<Installation> {
        let installation = installation.trim();
        let id = if installation.is_empty() {
            self.select_installation(&*self.require().await?, &[repository.to_owned()]).await?
        } else {
            let invalid = |_| Error::Invalid(format!("not a GitHub installation id: '{installation}'"));
            installation.parse().map_err(invalid)?
        };
        self.client(id).await
    }

    /// Whether a token could be minted: an App with a key and an installation.
    pub async fn can_mint_tokens(&self) -> bool {
        let Ok(Some(config)) = self.config().await else { return false };
        let has_key = !(config.kms_key_version.is_empty() && config.private_key.is_empty());
        has_key
            && match self.select_installation(&config, &[]).await {
                Ok(_) => true,
                Err(_) => self.installations().await.is_ok_and(|all| all.iter().any(|i| !i.details.suspended)),
            }
    }

    /// A token for an agent or a tool server, narrowed to `repositories`
    /// (`owner/name`) and `permissions` when given.
    pub async fn installation_token(&self, repositories: &[String], permissions: &Permissions) -> Result<String> {
        let config = self.require().await?;
        let installation = self.select_installation(&config, repositories).await?;
        self.tokens(&config)?.token(installation, repositories, permissions).await
    }

    /// Forget a token GitHub refused; the next one is minted anew.
    pub async fn invalidate_token(&self, repositories: &[String], permissions: &Permissions) -> Result<()> {
        let config = self.require().await?;
        let installation = self.select_installation(&config, repositories).await?;
        self.tokens(&config)?.invalidate(installation, repositories, permissions).await;
        Ok(())
    }

    /// What the installation serving `repositories` was granted, if known.
    pub async fn granted_permissions(&self, repositories: &[String]) -> Option<Permissions> {
        let config = self.require().await.ok()?;
        let installation = self.select_installation(&config, repositories).await.ok()?;
        self.tokens(&config).ok()?.permissions(installation).await
    }

    /// Check `X-Hub-Signature-256` over the raw body. `false` without a
    /// webhook secret.
    pub async fn verify_signature(&self, body: &[u8], header: Option<&str>) -> bool {
        let config = self.config().await.unwrap_or_else(|error| {
            tracing::error!(%error, "the GitHub settings cannot be read, so no delivery can be verified");
            None
        });
        let Some(config) = config else { return false };
        let header = header.unwrap_or_default().trim();
        // GitHub always names the algorithm; a bare digest is not from GitHub.
        header.to_lowercase().starts_with("sha256=") && signature::valid(&config.webhook_secret, body, header)
    }

    /// Whether carrier can act as the App. Kept for a short while.
    pub async fn status(&self) -> GitHubStatus {
        let probed = self.status.get(|| async { Ok::<_, Error>(self.probe().await) }).await;
        probed.unwrap_or_else(|e| Status::unavailable(e).into())
    }

    /// [`Self::status`] asked anew.
    pub async fn test_connection(&self) -> GitHubStatus {
        self.status.clear().await;
        self.status().await
    }

    async fn probe(&self) -> GitHubStatus {
        let config = match self.config().await {
            Ok(Some(config)) => config,
            Ok(None) => return Status::not_configured().into(),
            Err(error) => return Status::unavailable(error).into(),
        };
        let tokens = match self.tokens(&config) {
            Ok(tokens) => tokens,
            Err(error) => return Status::unavailable(error).into(),
        };
        let api = AppApi(&tokens);
        let answers = async { Ok::<_, ApiError>((api.app().await?, api.installations().await?)) };
        match answers.await {
            Err(error) if error.is(401) => {
                Status::unavailable("GitHub rejected the App JWT (App ID or key wrong?)").into()
            }
            Err(error) => Status::unavailable(error).into(),
            Ok((app, installations)) => {
                let name = first_text([&app["slug"], &app["name"], &json!(config.app_id)]);
                let mut detail = format!("App '{name}'; {} installation(s) on GitHub", installations.len());
                if config.webhook_secret.is_empty() {
                    detail += "; no webhook secret: GitHub events are refused";
                }
                GitHubStatus { status: Status::ok(Some(detail)), app_slug: app["slug"].as_str().map(str::to_owned) }
            }
        }
    }

    /// The settings page.
    pub async fn describe(&self, webhook_url: &str, setup_url: &str) -> Result<SettingsView<GitHubView>> {
        let doc = self.overrides.load().await?;
        let deployed = self.deployment.deployed();
        let GitHubStatus { status, app_slug } = self.status().await;
        let mut plain = match (&doc, &deployed) {
            (Some(doc), _) => PlainSettings::of(doc),
            (None, Some(_)) => self.deployment.plain(),
            (None, None) => PlainSettings::default(),
        };
        let or_default = |url: &mut String, default: &str| {
            if url.is_empty() {
                default.clone_into(url);
            }
        };
        or_default(&mut plain.api_url, DEFAULT_API_URL);
        or_default(&mut plain.web_url, DEFAULT_WEB_URL);
        let has_webhook_secret = match &doc {
            Some(doc) => doc.secret("webhook_secret").kind().is_some(),
            None => deployed.as_ref().is_some_and(|d| d.contains(&"webhook_secret")),
        };
        let can_install = !plain.app_slug.is_empty() && has_webhook_secret;
        // What GitHub says wins over what was typed in.
        plain.app_slug = app_slug.unwrap_or(plain.app_slug);
        let fields = GitHubView {
            can_install,
            can_create_app: self.overrides.editable() && self.overrides.codec().can_encrypt(),
            webhook_url: webhook_url.to_owned(),
            setup_url: setup_url.to_owned(),
            plain,
        };
        Ok(self.overrides.view(doc.as_ref(), deployed.as_deref(), &SECRETS, fields, status))
    }

    /// Store or change the override. A first override of deployment settings
    /// starts from their plain values.
    pub async fn save(&self, update: &GitHubSettingsRequest, actor: Option<&str>) -> Result<()> {
        self.overrides.require_store()?;
        let current = self.overrides.load().await?;
        let deployed = self.deployment.deployed();
        let base = match (&current, &deployed) {
            (Some(doc), _) => PlainSettings::of(doc),
            (None, Some(_)) => self.deployment.plain(),
            (None, None) => PlainSettings::default(),
        };
        let pick = |new: &Option<String>, old: &str| new.as_deref().unwrap_or(old).trim().to_owned();
        let plain = PlainSettings {
            app_id: pick(&update.app_id, &base.app_id),
            app_slug: pick(&update.app_slug, &base.app_slug),
            client_id: pick(&update.client_id, &base.client_id),
            api_url: pick(&update.api_url, &base.api_url),
            web_url: pick(&update.web_url, &base.web_url),
            kms_key_version: pick(&update.kms_key_version, &base.kms_key_version),
        };
        let plain = plain.with_urls()?;
        plain.check()?;
        if let Some(key) = update.private_key.as_ref().map(SecretInput::text).filter(|k| !k.is_empty()) {
            // Refuse a malformed key now, not when it is first used.
            RsaSigner::from_pem(key)?;
        }
        let Value::Object(mut fields) = json!(plain) else { return Err(Error::internal("settings are not an object")) };
        let inputs = [&update.private_key, &update.webhook_secret, &update.client_secret];
        let deployed = |field| deployed.as_ref().is_some_and(|d| d.contains(&field));
        let edits: Vec<_> = SECRETS
            .into_iter()
            .zip(inputs)
            .map(|(field, input)| SecretEdit { field, input: input.as_ref(), deployed: deployed(field) })
            .collect();
        let old_url = if base.api_url.is_empty() { DEFAULT_API_URL } else { &base.api_url };
        self.overrides.merge_secrets(&mut fields, &edits, current.as_ref(), (old_url, &plain.api_url)).await?;
        if plain.kms_key_version.is_empty() && !fields.contains_key("private_key") {
            return Err(Error::Invalid("give the App's KMS key version or its private key".into()));
        }
        self.overrides.save(fields, actor).await?;
        self.invalidate().await;
        Ok(())
    }

    /// Remove the override: the deployment's App, if any, is used again.
    pub async fn delete(&self) -> Result<()> {
        self.overrides.delete().await?;
        self.invalidate().await;
        Ok(())
    }

    /// The routing policy. A stored one that is invalid routes nothing.
    pub async fn policy(&self) -> Result<GitHubPolicy> {
        let Some(doc) = self.policy.load().await? else { return Ok(GitHubPolicy::default()) };
        Ok(GitHubPolicy::parse(doc.fields.into()).unwrap_or_else(|error| {
            tracing::error!(%error, "the stored GitHub policy is invalid; no rule applies until it is saved again");
            GitHubPolicy::default()
        }))
    }

    /// The policy page.
    pub async fn describe_policy(&self) -> Result<PolicyView> {
        let doc = self.policy.load().await?;
        Ok(PolicyView {
            policy: self.policy().await?,
            known_events: super::events::EventKind::ALL.iter().map(|k| k.as_str()).collect(),
            editable: self.policy.editable(),
            updated_by: doc.as_ref().and_then(|d| d.updated_by.clone()),
            updated_at: doc.and_then(|d| d.updated_at).map(|t| t.to_rfc3339()),
        })
    }

    /// Validate and store a policy. Unknown top-level keys are ignored.
    pub async fn save_policy(&self, body: &Object, actor: Option<&str>) -> Result<()> {
        self.policy.require_store()?;
        let known = ["rules", "auto_merge", "dependabot_groups"];
        let body: Object =
            body.iter().filter(|(k, _)| known.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
        let policy = GitHubPolicy::parse(body.into())?;
        let Value::Object(fields) = json!(policy) else { return Err(Error::internal("policy is not an object")) };
        self.policy.save(fields, actor).await
    }
}

/// The policy page.
#[derive(Debug, Clone, Serialize)]
pub struct PolicyView {
    /// The policy in effect.
    #[serde(flatten)]
    pub policy: GitHubPolicy,
    /// What a rule's `events` may name.
    pub known_events: Vec<&'static str>,
    /// Whether it can be saved.
    pub editable: bool,
    /// Who saved it.
    pub updated_by: Option<String>,
    /// When, RFC 3339.
    pub updated_at: Option<String>,
}

/// SHA-256 based key that signs install states, derived from the webhook secret.
pub(super) fn state_key(config: &GitHubConfig) -> Vec<u8> {
    jws::hmac_sha256(config.webhook_secret.as_bytes(), b"carrier-github-install-state")
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;

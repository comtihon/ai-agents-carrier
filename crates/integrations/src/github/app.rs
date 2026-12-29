//! One GitHub App: its settings, stored or the deployment's, its tokens and the
//! connection test.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use carrier_core::{json, Error, Result, Value};
use carrier_net::gcp::GcpClient;
use carrier_net::jws::RsaSigner;
use serde::Serialize;

use super::api::{AppApi, Rest};
use super::config::{GitHubConfig, GitHubDeployment, GitHubSettingsRequest, PlainSettings, DEFAULT_API_URL, SECRETS};
use super::settings::GitHubDeps;
use super::tokens::{permissions_in, AppKey, AppTokens, Permissions};
use crate::shared::cache::Cached;
use crate::shared::http::{ApiError, Status};
use crate::shared::json::first_text;
use crate::shared::secrets::SecretInput;
use crate::shared::settings::{Clients, IntegrationDoc, Overrides, SecretEdit, Source, CONFIG_TTL, STATUS_TTL};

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

/// What GitHub said about the App.
#[derive(Clone)]
pub(super) struct Probe {
    pub status: GitHubStatus,
    pub permissions: Permissions,
    /// GitHub's views of its installations.
    pub installations: Vec<Value>,
}

impl From<Status> for Probe {
    fn from(status: Status) -> Self {
        Self { status: status.into(), permissions: Permissions::new(), installations: Vec::new() }
    }
}

type KeyedTokens = Option<(GitHubConfig, Arc<AppTokens>)>;

/// The settings of one App and what is made from them.
pub(super) struct AppSettings {
    /// Of this App only, besides the addresses.
    pub deployment: GitHubDeployment,
    pub overrides: Overrides,
    clients: Clients,
    gcp: Option<GcpClient>,
    /// Whether GitHub sends its events here.
    has_webhook: bool,
    config: Cached<Option<Arc<GitHubConfig>>>,
    probed: Cached<Probe>,
    tokens: Mutex<KeyedTokens>,
}

impl AppSettings {
    /// `id` is where the override is stored.
    pub fn new(id: String, has_webhook: bool, deployment: GitHubDeployment, deps: &GitHubDeps) -> Self {
        Self {
            deployment,
            overrides: Overrides::new(id, deps.settings.clone(), deps.vault.clone()),
            clients: deps.clients.clone(),
            gcp: deps.gcp.clone(),
            has_webhook,
            config: Cached::new(CONFIG_TTL),
            probed: Cached::new(STATUS_TTL),
            tokens: Mutex::default(),
        }
    }

    pub async fn invalidate(&self) {
        self.config.clear().await;
        self.probed.clear().await;
    }

    /// The settings in effect; `None` when the App is not set up. A stored
    /// override that cannot be used is an error, never the deployment's App.
    pub async fn config(&self) -> Result<Option<Arc<GitHubConfig>>> {
        self.config.get(|| self.resolve()).await
    }

    async fn resolve(&self) -> Result<Option<Arc<GitHubConfig>>> {
        if self.overrides.is_off().await? {
            return Ok(None);
        }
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

    pub fn rest(&self, source: Source, api_url: &str) -> Rest {
        let timeout = self.deployment.timeout;
        let timeout = if timeout.is_zero() { Duration::from_secs(15) } else { timeout };
        Rest { http: self.clients.of(source).clone(), api_url: api_url.to_owned(), timeout }
    }

    /// One token source per App key, so tokens stay cached across calls.
    pub fn tokens(&self, config: &GitHubConfig) -> Result<Arc<AppTokens>> {
        let mut slot = self.tokens.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, tokens)) = slot.as_ref().filter(|(known, _)| known == config) {
            return Ok(Arc::clone(tokens));
        }
        let key = AppKey::of(&config.kms_key_version, &config.private_key, self.gcp.as_ref())?;
        let tokens = Arc::new(AppTokens::new(config.app_id.clone(), key, self.rest(config.source, &config.api_url)));
        *slot = Some((config.clone(), Arc::clone(&tokens)));
        Ok(tokens)
    }

    /// Whether carrier can act as the App. Kept for a short while.
    pub async fn probe(&self) -> Probe {
        let probed = self.probed.get(|| async { Ok::<_, Error>(self.ask().await) }).await;
        probed.unwrap_or_else(|e| Status::unavailable(e).into())
    }

    /// [`Self::probe`] asked anew.
    pub async fn probe_again(&self) -> Probe {
        self.probed.clear().await;
        self.probe().await
    }

    async fn ask(&self) -> Probe {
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
                if self.has_webhook && config.webhook_secret.is_empty() {
                    detail += "; no webhook secret: GitHub events are refused";
                }
                let app_slug = app["slug"].as_str().map(str::to_owned);
                let status = GitHubStatus { status: Status::ok(Some(detail)), app_slug };
                Probe { status, permissions: permissions_in(&app).unwrap_or_default(), installations }
            }
        }
    }

    /// Whether a key that GitHub hands over can be stored.
    pub fn can_store_keys(&self) -> bool {
        self.overrides.editable() && self.overrides.codec().can_encrypt()
    }

    pub async fn configured(&self) -> Result<bool> {
        Ok(self.overrides.load().await?.is_some() || self.deployment.configured())
    }

    /// The plain settings to show and to start changes from.
    pub fn plain(&self, doc: Option<&IntegrationDoc>) -> PlainSettings {
        match doc {
            Some(doc) => PlainSettings::of(doc),
            None if self.deployment.configured() => self.deployment.plain(),
            None => PlainSettings::default(),
        }
    }

    /// Store or change the override. A first override of deployment settings
    /// starts from their plain values.
    pub async fn save(&self, update: &GitHubSettingsRequest, actor: Option<&str>) -> Result<()> {
        self.overrides.require_store()?;
        let current = self.overrides.load().await?;
        let deployed = self.deployment.deployed();
        let base = self.plain(current.as_ref());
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
}

//! Settings, secrets and the connection test of the Sentry integration.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::ports::Repository;
use carrier_core::{json, Error, Object, Result};
use serde::{Deserialize, Serialize};

use super::client::{organization, SentryClient};
use crate::shared::cache::Cached;
use crate::shared::http::Status;
use crate::shared::secrets::{SecretInput, Vault};
use crate::shared::settings::{
    https_base, Clients, IntegrationDoc, Overrides, SecretEdit, SettingsView, Source, CONFIG_TTL, STATUS_TTL,
};
use crate::shared::signature;

const DEFAULT_URL: &str = "https://sentry.io";
const SECRETS: [&str; 2] = ["auth_token", "client_secret"];

/// The deployment's settings (`SENTRY_*`). Empty strings are unset.
#[derive(Clone, Default)]
pub struct SentryDeployment {
    /// `SENTRY_URL`; empty = sentry.io.
    pub url: String,
    /// `SENTRY_ORG`.
    pub org: String,
    /// `SENTRY_AUTH_TOKEN`.
    pub auth_token: String,
    /// `SENTRY_CLIENT_SECRET`: signs the webhooks.
    pub client_secret: String,
    /// `SENTRY_TIMEOUT_SECONDS`; zero = 15 s.
    pub timeout: Duration,
}

impl SentryDeployment {
    fn deployed(&self) -> Option<Vec<&'static str>> {
        let set = [(SECRETS[0], &self.auth_token), (SECRETS[1], &self.client_secret)];
        let configured = !self.org.trim().is_empty() && !self.auth_token.trim().is_empty();
        configured.then(|| set.into_iter().filter(|(_, v)| !v.trim().is_empty()).map(|(name, _)| name).collect())
    }
}

/// What [`Sentry`] is built from.
pub struct SentryDeps {
    /// The `integrations` collection; `None`: settings cannot be changed.
    pub settings: Option<Arc<dyn Repository<IntegrationDoc>>>,
    /// Protects typed-in secrets (with `SENTRY_SECRET_KMS_KEY`, if set).
    pub vault: Vault,
    /// HTTP clients.
    pub clients: Clients,
}

/// Body of `PUT /integrations/sentry`. Absent fields keep what is stored; a
/// secret of `{"value": ""}` is cleared.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SentrySettingsRequest {
    /// Base URL.
    pub url: Option<String>,
    /// Organization slug.
    pub org: Option<String>,
    /// Token of the internal integration.
    pub auth_token: Option<SecretInput>,
    /// Client secret of the internal integration.
    pub client_secret: Option<SecretInput>,
}

/// The settings page of the Sentry integration.
#[derive(Debug, Clone, Serialize)]
pub struct SentryView {
    /// Base URL.
    pub url: String,
    /// Organization slug.
    pub org: String,
    /// URL to enter in Sentry.
    pub webhook_url: String,
}

/// The settings in effect. Lives in memory only.
struct Config {
    client: SentryClient,
    client_secret: String,
}

/// The Sentry integration.
pub struct Sentry {
    deployment: SentryDeployment,
    clients: Clients,
    overrides: Overrides,
    config: Cached<Option<Arc<Config>>>,
    status: Cached<Status>,
}

impl Sentry {
    /// An integration; nothing is contacted yet.
    pub fn new(deployment: SentryDeployment, deps: SentryDeps) -> Self {
        Self {
            deployment,
            clients: deps.clients,
            overrides: Overrides::new("sentry", deps.settings, deps.vault),
            config: Cached::new(CONFIG_TTL),
            status: Cached::new(STATUS_TTL),
        }
    }

    /// `None` when Sentry is not set up. A stored override that cannot be used
    /// is an error, never the deployment's settings.
    async fn config(&self) -> Result<Option<Arc<Config>>> {
        self.config.get(|| self.resolve()).await
    }

    async fn resolve(&self) -> Result<Option<Arc<Config>>> {
        if self.overrides.is_off().await? {
            return Ok(None);
        }
        let deployment = &self.deployment;
        let stored = self.overrides.load().await?.filter(|doc| doc.secret(SECRETS[0]).kind().is_some());
        let (source, url, org, token, client_secret) = if let Some(doc) = stored {
            let url = base_url(&doc.text("url"))?;
            let codec = self.overrides.codec();
            let token = codec.reveal(SECRETS[0], &doc.secret(SECRETS[0]), &url).await?;
            let client_secret = codec.reveal(SECRETS[1], &doc.secret(SECRETS[1]), &url).await?;
            (Source::Ui, url, doc.text("org"), token, client_secret)
        } else if deployment.deployed().is_some() {
            let [token, client_secret] = [&deployment.auth_token, &deployment.client_secret].map(|s| s.trim().into());
            (Source::Env, base_url(&deployment.url)?, deployment.org.clone(), token, client_secret)
        } else {
            return Ok(None);
        };
        let timeout = if deployment.timeout.is_zero() { Duration::from_secs(15) } else { deployment.timeout };
        let client = SentryClient {
            http: self.clients.of(source).clone(),
            base_url: url,
            organization: organization(&org)?,
            token,
            timeout,
        };
        Ok(Some(Arc::new(Config { client, client_secret })))
    }

    /// Calls with the settings in effect.
    pub async fn client(&self) -> Result<SentryClient> {
        match self.config().await? {
            Some(config) => Ok(config.client.clone()),
            None => Err(self.overrides.missing("Sentry").await),
        }
    }

    /// Whether an administrator turned it off.
    pub async fn is_off(&self) -> Result<bool> {
        self.overrides.is_off().await
    }

    /// Turn it on or off; its settings stay.
    pub async fn turn(&self, on: bool, actor: Option<&str>) -> Result<()> {
        self.overrides.turn(on, actor).await?;
        self.invalidate().await;
        Ok(())
    }

    /// Where its settings come from, also while it is off.
    pub async fn source(&self) -> Result<Option<Source>> {
        let deployed = self.deployment.deployed().map(|_| Source::Env);
        Ok(self.overrides.load().await?.map(|_| Source::Ui).or(deployed))
    }

    /// Check `Sentry-Hook-Signature` over the raw body. `false` without a
    /// client secret.
    pub async fn verify_signature(&self, body: &[u8], header: Option<&str>) -> bool {
        let config = self.config().await.unwrap_or_else(|error| {
            tracing::error!(%error, "the Sentry settings cannot be read, so no webhook can be verified");
            None
        });
        let Some(config) = config else { return false };
        signature::valid(&config.client_secret, body, header.unwrap_or_default())
    }

    /// Whether Sentry accepts the settings. Kept for a short while.
    pub async fn status(&self) -> Status {
        let probed = self.status.get(|| async { Ok::<_, Error>(self.probe().await) }).await;
        probed.unwrap_or_else(Status::unavailable)
    }

    async fn probe(&self) -> Status {
        let config = match self.config().await {
            Ok(Some(config)) => config,
            Ok(None) => return Status::not_configured(),
            Err(error) => return Status::unavailable(error),
        };
        match config.client.organization_details().await {
            Err(error) if error.is(401) || error.is(403) => Status::unavailable("Sentry rejected the auth token"),
            Err(error) if error.is(404) => Status::unavailable("Sentry organization not found"),
            Err(error) => Status::unavailable(error),
            Ok(_) if config.client_secret.is_empty() => {
                Status::ok(Some("no client secret: the Sentry webhook trigger is disabled".into()))
            }
            Ok(_) => Status::ok(None),
        }
    }

    /// URL and organization an update starts from.
    fn base(&self, doc: Option<&IntegrationDoc>) -> (String, String) {
        let (url, org) = match doc {
            Some(doc) => (doc.text("url"), doc.text("org")),
            None if self.deployment.deployed().is_some() => {
                (self.deployment.url.trim().to_owned(), self.deployment.org.trim().to_owned())
            }
            None => Default::default(),
        };
        (if url.is_empty() { DEFAULT_URL.into() } else { url }, org)
    }

    /// The settings page.
    pub async fn describe(&self, webhook_url: &str) -> Result<SettingsView<SentryView>> {
        let doc = self.overrides.load().await?;
        let (url, org) = self.base(doc.as_ref());
        let fields = SentryView { url, org, webhook_url: webhook_url.to_owned() };
        let status = self.status().await;
        Ok(self.overrides.view(doc.as_ref(), self.deployment.deployed().as_deref(), &SECRETS, fields, status))
    }

    /// Store or change the override. A first override of deployment settings
    /// starts from their URL and organization.
    pub async fn save(&self, update: &SentrySettingsRequest, actor: Option<&str>) -> Result<()> {
        self.overrides.require_store()?;
        let current = self.overrides.load().await?;
        let deployed = self.deployment.deployed().unwrap_or_default();
        let (old_url, old_org) = self.base(current.as_ref());
        let url = base_url(update.url.as_deref().filter(|u| !u.trim().is_empty()).unwrap_or(&old_url))?;
        let org = organization(update.org.as_deref().unwrap_or(&old_org))?;
        let mut fields = Object::from_iter([("url".to_owned(), json!(url)), ("org".to_owned(), json!(org))]);
        let inputs = [&update.auth_token, &update.client_secret];
        let edits: Vec<_> = SECRETS
            .into_iter()
            .zip(inputs)
            .map(|(field, input)| SecretEdit { field, input: input.as_ref(), deployed: deployed.contains(&field) })
            .collect();
        self.overrides.merge_secrets(&mut fields, &edits, current.as_ref(), (&old_url, &url)).await?;
        if !fields.contains_key(SECRETS[0]) {
            return Err(Error::Invalid("an auth token is required".into()));
        }
        self.overrides.save(fields, actor).await?;
        self.invalidate().await;
        Ok(())
    }

    /// Remove the override: the deployment's settings, if any, apply again.
    pub async fn delete(&self) -> Result<()> {
        self.overrides.delete().await?;
        self.invalidate().await;
        Ok(())
    }

    async fn invalidate(&self) {
        self.config.clear().await;
        self.status.clear().await;
    }
}

fn base_url(url: &str) -> Result<String> {
    https_base("the Sentry URL", if url.trim().is_empty() { DEFAULT_URL } else { url })
}

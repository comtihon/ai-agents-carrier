//! The GitHub App's settings: of the deployment, typed into the UI, in effect.

use std::time::Duration;

use carrier_core::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::shared::secrets::SecretInput;
use crate::shared::settings::{https_base, IntegrationDoc, Source};

pub(super) const DEFAULT_API_URL: &str = "https://api.github.com";
pub(super) const DEFAULT_WEB_URL: &str = "https://github.com";
pub(super) const SECRETS: [&str; 3] = ["private_key", "webhook_secret", "client_secret"];

/// The deployment's App (`GITHUB_APP_*`). Empty strings are unset.
#[derive(Clone, Default)]
pub struct GitHubDeployment {
    /// `GITHUB_APP_ID`.
    pub app_id: String,
    /// `GITHUB_APP_SLUG`.
    pub app_slug: String,
    /// `GITHUB_APP_CLIENT_ID`.
    pub client_id: String,
    /// `GITHUB_API_URL`; empty = github.com.
    pub api_url: String,
    /// `GITHUB_WEB_URL`; empty = github.com.
    pub web_url: String,
    /// `GITHUB_APP_KMS_KEY_VERSION`: signs instead of a private key.
    pub kms_key_version: String,
    /// `GITHUB_APP_PRIVATE_KEY`, PEM.
    pub private_key: String,
    /// `GITHUB_APP_WEBHOOK_SECRET`.
    pub webhook_secret: String,
    /// `GITHUB_APP_CLIENT_SECRET`.
    pub client_secret: String,
    /// `GITHUB_APP_INSTALLATION_ID`.
    pub installation_id: String,
    /// `GITHUB_TIMEOUT_SECONDS`; zero = 15 s.
    pub timeout: Duration,
    /// `GITHUB_EXTRA_APPS`.
    pub extra_apps: Vec<ExtraApp>,
}

/// An App besides the main one. Empty strings are unset.
#[derive(Clone, Default)]
pub struct ExtraApp {
    /// What steps call it.
    pub name: String,
    /// `GITHUB_EXTRA_APP_<NAME>_ID`.
    pub app_id: String,
    /// `GITHUB_EXTRA_APP_<NAME>_KMS_KEY_VERSION`.
    pub kms_key_version: String,
    /// `GITHUB_EXTRA_APP_<NAME>_PRIVATE_KEY`, PEM.
    pub private_key: String,
}

impl GitHubDeployment {
    pub(super) fn configured(&self) -> bool {
        !self.app_id.trim().is_empty()
            && !(self.kms_key_version.trim().is_empty() && self.private_key.trim().is_empty())
    }

    pub(super) fn secret(&self, field: &str) -> &str {
        match field {
            "private_key" => self.private_key.trim(),
            "webhook_secret" => self.webhook_secret.trim(),
            _ => self.client_secret.trim(),
        }
    }

    pub(super) fn deployed(&self) -> Option<Vec<&'static str>> {
        self.configured().then(|| SECRETS.into_iter().filter(|f| !self.secret(f).is_empty()).collect())
    }

    pub(super) fn plain(&self) -> PlainSettings {
        PlainSettings {
            app_id: self.app_id.trim().to_owned(),
            app_slug: self.app_slug.trim().to_owned(),
            client_id: self.client_id.trim().to_owned(),
            api_url: self.api_url.trim().to_owned(),
            web_url: self.web_url.trim().to_owned(),
            kms_key_version: self.kms_key_version.trim().to_owned(),
        }
    }
}

/// The settings that are not secret, as stored and shown.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlainSettings {
    /// Number of the App.
    pub app_id: String,
    /// Last part of `https://github.com/apps/<slug>`.
    pub app_slug: String,
    /// OAuth client id.
    pub client_id: String,
    /// REST API base.
    pub api_url: String,
    /// Web base.
    pub web_url: String,
    /// Cloud KMS key version that signs for the App.
    pub kms_key_version: String,
}

impl PlainSettings {
    pub(super) fn of(doc: &IntegrationDoc) -> Self {
        Self {
            app_id: doc.text("app_id"),
            app_slug: doc.text("app_slug"),
            client_id: doc.text("client_id"),
            api_url: doc.text("api_url"),
            web_url: doc.text("web_url"),
            kms_key_version: doc.text("kms_key_version"),
        }
    }

    pub(super) fn with_urls(mut self) -> Result<Self> {
        self.api_url = github_url(&self.api_url, DEFAULT_API_URL)?;
        self.web_url = github_url(&self.web_url, DEFAULT_WEB_URL)?;
        Ok(self)
    }

    pub(super) fn check(&self) -> Result<()> {
        if self.app_id.is_empty() || !self.app_id.chars().all(|c| c.is_ascii_digit()) {
            return Err(Error::Invalid("the App ID is the number on the App's settings page".into()));
        }
        if !self.app_slug.chars().all(|c| c.is_alphanumeric() || c == '-') {
            return Err(Error::Invalid("the App slug is the last part of https://github.com/apps/<slug>".into()));
        }
        Ok(())
    }
}

/// `url`, else `default`, as an https base URL.
pub(super) fn github_url(url: &str, default: &str) -> Result<String> {
    https_base("the GitHub URL", if url.trim().is_empty() { default } else { url })
}

/// Body of `PUT /integrations/github`. Absent fields keep what is stored; a
/// secret of `{"value": ""}` is cleared.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct GitHubSettingsRequest {
    /// See [`PlainSettings`].
    pub app_id: Option<String>,
    /// See [`PlainSettings`].
    pub app_slug: Option<String>,
    /// See [`PlainSettings`].
    pub client_id: Option<String>,
    /// See [`PlainSettings`].
    pub api_url: Option<String>,
    /// See [`PlainSettings`].
    pub web_url: Option<String>,
    /// See [`PlainSettings`].
    pub kms_key_version: Option<String>,
    /// PEM private key.
    pub private_key: Option<SecretInput>,
    /// Signs deliveries.
    pub webhook_secret: Option<SecretInput>,
    /// OAuth client secret.
    pub client_secret: Option<SecretInput>,
}

/// The settings in effect, secrets revealed. Lives in memory only.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct GitHubConfig {
    pub source: Source,
    pub app_id: String,
    pub app_slug: String,
    pub client_id: String,
    pub api_url: String,
    pub web_url: String,
    pub kms_key_version: String,
    pub private_key: String,
    pub webhook_secret: String,
    pub client_secret: String,
}

impl GitHubConfig {
    pub(super) fn new(
        source: Source,
        plain: PlainSettings,
        [private_key, webhook_secret, client_secret]: [String; 3],
    ) -> Self {
        Self {
            source,
            app_id: plain.app_id,
            app_slug: plain.app_slug,
            client_id: plain.client_id,
            api_url: plain.api_url,
            web_url: plain.web_url,
            kms_key_version: plain.kms_key_version,
            private_key,
            webhook_secret,
            client_secret,
        }
    }
}

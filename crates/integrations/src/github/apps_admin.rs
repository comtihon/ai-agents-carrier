//! Managing the Apps of [`super::apps`]: what super admins see and change.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::{json, Error, Result, Value};
use futures::future::try_join_all;
use serde::{Deserialize, Serialize};

use super::app::Probe;
use super::apps::{check_name, STORED};
use super::config::{GitHubSettingsRequest, PlainSettings, DEFAULT_API_URL, DEFAULT_WEB_URL};
use super::limits::AppLimits;
use super::manifest::{self, CarrierUrls, ManifestStart};
use super::settings::GitHub;
use super::setup::Target;
use super::tokens::Permissions;
use crate::shared::http::Status;
use crate::shared::secrets::SecretInput;
use crate::shared::settings::{SettingsView, Source};

/// Body of `PUT /integrations/github/apps/{name}`. Absent fields keep what is
/// stored.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AppRequest {
    /// Number of the App.
    pub app_id: Option<String>,
    /// Cloud KMS key version that signs for it.
    pub kms_key_version: Option<String>,
    /// PEM private key.
    pub private_key: Option<SecretInput>,
}

/// Body of `POST /integrations/github/apps/{name}/manifest`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AppManifestRequest {
    /// Its name on GitHub.
    pub app_name: String,
    /// Organization to create it in; blank: the admin's own account.
    pub organization: Option<String>,
    /// Permission → `read` or `write`.
    pub permissions: BTreeMap<String, String>,
}

/// All of them.
#[derive(Debug, Clone, Serialize)]
pub struct AppsView {
    /// Whether settings can be saved.
    pub editable: bool,
    /// Whether the key of an App created on GitHub can be stored.
    pub can_create_app: bool,
    /// By name.
    pub apps: Vec<SettingsView<AppView>>,
}

/// One of them.
#[derive(Debug, Clone, Serialize)]
pub struct AppView {
    /// What steps call it.
    pub name: String,
    #[serde(flatten)]
    plain: PlainSettings,
    /// What GitHub says it may do.
    pub permissions: Permissions,
    /// Where it is installed.
    pub installations: Vec<Value>,
    /// GitHub's page to install it, when its slug is known.
    pub install_url: Option<String>,
    /// What it may be used for; `None` when that cannot be read, and then it is
    /// not used at all.
    pub limits: Option<AppLimits>,
}

fn unknown(name: &str) -> Error {
    Error::NotFound(format!("this carrier has no GitHub App '{name}'"))
}

impl GitHub {
    /// What steps can name in `app`.
    pub async fn app_names(&self) -> Result<Vec<String>> {
        let mut names: BTreeSet<String> = self.apps.deployed.keys().cloned().collect();
        if let Some(store) = &self.deps.settings {
            let stored = store.list().await?;
            let stored = stored.iter().filter_map(|doc| doc.id.strip_prefix(STORED));
            names.extend(stored.filter(|name| check_name(name).is_ok()).map(str::to_owned));
        }
        Ok(names.into_iter().collect())
    }

    pub(super) async fn require_app(&self, name: &str) -> Result<()> {
        check_name(name)?;
        if self.apps.deployed.contains_key(name) || self.app(name).overrides.load().await?.is_some() {
            return Ok(());
        }
        Err(unknown(name))
    }

    /// All of them, with what GitHub says about each.
    pub async fn describe_apps(&self) -> Result<AppsView> {
        let names = self.app_names().await?;
        Ok(AppsView {
            editable: self.main.overrides.editable(),
            can_create_app: self.main.can_store_keys(),
            apps: try_join_all(names.iter().map(|name| self.describe_app(name))).await?,
        })
    }

    /// One of them.
    pub async fn describe_app(&self, name: &str) -> Result<SettingsView<AppView>> {
        self.require_app(name).await?;
        let app = self.app(name);
        let doc = app.overrides.load().await?;
        let deployed = app.deployment.deployed();
        let Probe { status, permissions, installations } = app.probe().await;
        let mut plain = app.plain(doc.as_ref());
        for (url, default) in [(&mut plain.api_url, DEFAULT_API_URL), (&mut plain.web_url, DEFAULT_WEB_URL)] {
            if url.is_empty() {
                default.clone_into(url);
            }
        }
        plain.app_slug = status.app_slug.unwrap_or(plain.app_slug);
        let slug = Some(&plain.app_slug).filter(|slug| !slug.is_empty());
        let install_url = slug.map(|slug| format!("{}/apps/{slug}/installations/new", plain.web_url));
        let installation = |view: &Value| {
            json!({
                "account": view["account"]["login"], "repository_selection": view["repository_selection"],
                "suspended": !view["suspended_at"].is_null(),
            })
        };
        let installations = installations.iter().map(installation).collect();
        let limits = self.describe_limits(name).await?;
        let fields = AppView { name: name.into(), plain, permissions, installations, install_url, limits };
        let configured = doc.is_some() || deployed.is_some();
        let status = if configured { status.status } else { Status::unavailable(self.what_is_missing(name)) };
        let mut view = app.overrides.view(doc.as_ref(), deployed.as_deref(), &["private_key"], fields, status);
        // The deployment names it, even if it does not say enough.
        view.source = view.source.or(Some(Source::Env));
        Ok(view)
    }

    /// Ask GitHub about it anew.
    pub async fn test_app(&self, name: &str) -> Result<SettingsView<AppView>> {
        self.require_app(name).await?;
        self.app(name).probe_again().await;
        self.describe_app(name).await
    }

    /// Where the main App is, else where the deployment says: carrier works
    /// with one GitHub.
    async fn addresses(&self) -> Result<(String, String)> {
        if let Some(main) = self.config().await? {
            return Ok((main.api_url.clone(), main.web_url.clone()));
        }
        let plain = self.main.deployment.plain().with_urls()?;
        Ok((plain.api_url, plain.web_url))
    }

    /// Add it or change its override.
    pub async fn save_app(&self, name: &str, update: &AppRequest, actor: Option<&str>) -> Result<()> {
        check_name(name)?;
        let (api_url, web_url) = self.addresses().await?;
        let update = GitHubSettingsRequest {
            // Another App has another one; GitHub says which.
            app_slug: update.app_id.as_ref().map(|_| String::new()),
            app_id: update.app_id.clone(),
            kms_key_version: update.kms_key_version.clone(),
            private_key: update.private_key.clone(),
            api_url: Some(api_url),
            web_url: Some(web_url),
            ..GitHubSettingsRequest::default()
        };
        self.app(name).save(&update, actor).await
    }

    /// Remove what is stored: the deployment's App of that name, if any, is
    /// used again. Its limits stay, for that one or the next of this name.
    pub async fn delete_app(&self, name: &str) -> Result<()> {
        self.require_app(name).await?;
        self.app(name).delete().await
    }

    /// Begin "Create on GitHub" for the App `name`. It gets no webhook, no
    /// events and only the permissions asked for.
    pub async fn start_app_manifest(
        &self,
        name: &str,
        request: &AppManifestRequest,
        urls: &CarrierUrls,
        actor: Option<&str>,
    ) -> Result<ManifestStart> {
        let target = Target::named(name)?;
        self.can_create(&target, false, urls).await?;
        if request.app_name.trim().is_empty() {
            return Err(Error::Invalid("app_name is missing: what the App is called on GitHub".into()));
        }
        let app_name = manifest::app_name(Some(&request.app_name), &urls.base)?;
        let permissions = manifest::permissions(&request.permissions)?;
        let organization = manifest::organization(request.organization.as_deref())?;
        let addresses = self.addresses().await?;
        let state = self.seal_manifest_state(&target, false, &addresses, urls, actor).await?;
        Ok(ManifestStart {
            post_url: manifest::new_app_url(&addresses.1, &organization, &state)?,
            manifest: manifest::build_named(&app_name, &permissions, urls),
        })
    }
}

#[cfg(test)]
#[path = "apps_admin_tests.rs"]
mod tests;

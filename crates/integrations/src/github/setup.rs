//! Creating the App and connecting installations, by browser redirects.
//!
//! Both callbacks arrive without a carrier login. What proves that a super
//! admin started the flow is the `state`: signed (installation) or sealed with
//! KMS (App creation, when there is no App secret to sign with yet), valid for
//! an hour and only once.

use std::time::Duration;

use carrier_core::{json, Error, Object, Result};
use carrier_net::binding::url_host;
use carrier_net::mask::masker;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::api::{convert_manifest, user_sees_installation, AppApi};
use super::installations::{apply_view, Details, InstallationView};
use super::manifest::{self, CarrierUrls, ManifestRequest, ManifestStart};
use super::settings::{
    github_url, state_key, GitHub, GitHubConfig, GitHubSettingsRequest, DEFAULT_API_URL, DEFAULT_WEB_URL,
};
use crate::shared::http::ApiError;
use crate::shared::json::text;
use crate::shared::secrets::SecretInput;
use crate::shared::settings::Source;
use crate::shared::signature;

const STATE_TTL: i64 = 3600;
const STATE_FIELD: &str = "manifest_state";
const STATE_KIND: &str = "manifest";

/// Query of GitHub's redirect to the setup URL.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SetupQuery {
    /// The new or changed installation.
    pub installation_id: Option<String>,
    /// `install`, `update` or `request`.
    pub setup_action: Option<String>,
    /// From [`GitHub::install_url`].
    pub state: Option<String>,
    /// OAuth code, when the App asks users to authorize it.
    pub code: Option<String>,
}

/// How a redirect flow ended; the UI is sent to `#github-setup-<status>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupStatus {
    /// An organization owner has to approve first.
    Requested,
    /// A new installation is connected.
    Installed,
    /// A known one was read again.
    Updated,
}

impl SetupStatus {
    /// As used in the UI's fragment.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Installed => "installed",
            Self::Updated => "updated",
        }
    }
}

/// The App a manifest flow created.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CreatedApp {
    /// Its id.
    pub app_id: String,
    /// Its slug.
    pub app_slug: String,
}

fn expired(link: &str) -> Error {
    Error::BadRequest(format!("the {link} link expired or was not issued by this carrier; start again from carrier"))
}

impl GitHub {
    fn new_state(actor: Option<&str>) -> Object {
        let state = [
            ("n", json!(Uuid::new_v4().simple().to_string())),
            ("a", json!(actor.unwrap_or_default())),
            ("e", json!(Utc::now().timestamp() + STATE_TTL)),
        ];
        state.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
    }

    /// `true` once for an authentic state that has not expired.
    async fn use_state(&self, claims: &Object) -> Result<bool> {
        let nonce = claims.get("n").map(text).unwrap_or_default();
        let expires = claims.get("e").and_then(carrier_core::Value::as_i64).unwrap_or_default();
        let remaining = u64::try_from(expires - Utc::now().timestamp()).unwrap_or_default();
        if nonce.is_empty() || remaining == 0 {
            return Ok(false);
        }
        self.claims.claim(&format!("state:{nonce}"), Duration::from_secs(remaining)).await
    }

    /// GitHub's install page for the App, with a signed state.
    pub async fn install_url(&self, actor: Option<&str>) -> Result<String> {
        let config = self.require().await?;
        if config.app_slug.is_empty() {
            return Err(Error::Invalid("set the App slug first".into()));
        }
        if config.webhook_secret.is_empty() {
            return Err(Error::Invalid(
                "set the webhook secret first: it signs the install state and every event".into(),
            ));
        }
        let state = signature::seal_claims(&state_key(&config), &Self::new_state(actor).into());
        Ok(format!("{}/apps/{}/installations/new?state={state}", config.web_url, config.app_slug))
    }

    async fn open_install_state(&self, config: &GitHubConfig, state: Option<&str>) -> Result<Option<Object>> {
        let claims = state
            .filter(|_| !config.webhook_secret.is_empty())
            .and_then(|state| signature::open_claims(&state_key(config), state));
        match claims {
            Some(claims) if self.use_state(&claims).await? => Ok(Some(claims)),
            _ => Ok(None),
        }
    }

    /// Handle GitHub's redirect to the setup URL. Whatever the browser says,
    /// the installation is read from GitHub as the App. Without a valid state
    /// only a change to a connected installation is accepted.
    pub async fn complete_setup(&self, query: &SetupQuery) -> Result<SetupStatus> {
        let config = self.require().await?;
        let action = query.setup_action.as_deref().unwrap_or_default();
        if action == "request" {
            return Ok(SetupStatus::Requested);
        }
        let id = query.installation_id.as_deref().unwrap_or_default().trim().parse();
        let id: u64 = id.map_err(|_| Error::BadRequest("missing or invalid installation_id".into()))?;
        let claims = self.open_install_state(&config, query.state.as_deref()).await?;
        let known = self.installation(id).await?.is_some();
        if claims.is_none() && !(action == "update" && known) {
            return Err(expired("install"));
        }
        let code = query.code.as_deref().filter(|c| !c.is_empty());
        if let Some(code) = code.filter(|_| !(config.client_id.is_empty() || config.client_secret.is_empty())) {
            let rest = self.main.rest(config.source, &config.api_url);
            let credentials = (config.client_id.as_str(), config.client_secret.as_str());
            if !user_sees_installation(&rest, &config.web_url, credentials, code, id).await? {
                return Err(Error::Forbidden("the installing user cannot see this installation".into()));
            }
        }
        let actor = claims.as_ref().and_then(|c| c.get("a")).map(text).filter(|a| !a.is_empty());
        self.read_installation(id, actor).await?;
        Ok(if known { SetupStatus::Updated } else { SetupStatus::Installed })
    }

    /// Read a connected installation from GitHub again.
    pub async fn refresh_installation(&self, id: u64) -> Result<InstallationView> {
        if self.installation(id).await?.is_none() {
            return Err(Error::NotFound(format!("installation {id} is not connected")));
        }
        self.read_installation(id, None).await
    }

    async fn read_installation(&self, id: u64, actor: Option<String>) -> Result<InstallationView> {
        let known = self.installation(id).await?;
        let tokens = self.main.tokens(&*self.require().await?)?;
        let api = AppApi(&tokens);
        let failed = |error: ApiError| match error.status {
            Some(404) => Error::BadRequest("this installation does not belong to the configured GitHub App".into()),
            _ => Error::Upstream(error.to_string()),
        };
        let mut details = known.map_or_else(|| Details { created_by: actor, ..Details::default() }, |k| k.details);
        apply_view(&mut details, &api.installation(id).await.map_err(failed)?);
        details.repositories =
            if details.suspended { Vec::new() } else { api.repositories(id).await.map_err(failed)? };
        tracing::info!(installation = id, account = details.account, "GitHub installation stored");
        self.store_installation(id, details).await.map(Into::into)
    }

    async fn app_configured(&self) -> Result<bool> {
        Ok(self.main.overrides.load().await?.is_some() || self.main.deployment.configured())
    }

    /// Begin "Create GitHub App". Everything that could prevent storing the
    /// new App's key is checked before the App exists.
    pub async fn start_manifest(
        &self,
        request: &ManifestRequest,
        urls: &CarrierUrls,
        actor: Option<&str>,
    ) -> Result<ManifestStart> {
        self.main.overrides.require_store()?;
        if !request.replace && self.app_configured().await? {
            return Err(Error::Conflict(
                "a GitHub App is already configured; remove it first or replace it explicitly".into(),
            ));
        }
        if !self.main.overrides.codec().can_encrypt() {
            return Err(Error::Invalid(
                "no KMS key is configured (GITHUB_SECRET_KMS_KEY / INTEGRATION_SECRET_KMS_KEY), so the App's \
                 private key could not be stored; set one, or create the App by hand"
                    .into(),
            ));
        }
        if urls.base.trim().is_empty() {
            return Err(Error::Invalid("BASE_URL is not set: GitHub needs carrier's public URL".into()));
        }
        let given = |url: &Option<String>| url.as_deref().map(str::trim).unwrap_or_default().to_owned();
        let (web, api) = (given(&request.web_url), given(&request.api_url));
        let web_url = github_url(if web.is_empty() { &self.main.deployment.web_url } else { &web }, DEFAULT_WEB_URL)?;
        let api_url = if !api.is_empty() {
            github_url(&api, DEFAULT_API_URL)?
        } else if web.is_empty() && !self.main.deployment.api_url.trim().is_empty() {
            github_url(&self.main.deployment.api_url, DEFAULT_API_URL)?
        } else if url_host(&web_url) == url_host(DEFAULT_WEB_URL) {
            DEFAULT_API_URL.to_owned()
        } else {
            format!("{web_url}/api/v3")
        };
        let organization = manifest::organization(request.org.as_deref())?;
        let name = manifest::app_name(request.name.as_deref(), &urls.base)?;
        let mut state = Self::new_state(actor);
        state.insert("k".into(), json!(STATE_KIND));
        state.insert("r".into(), json!(request.replace));
        state.insert("w".into(), json!(web_url));
        state.insert("u".into(), json!(api_url));
        let state = json!(state).to_string();
        let state = self.main.overrides.codec().seal(STATE_FIELD, &state, &urls.base).await?;
        Ok(ManifestStart {
            post_url: manifest::new_app_url(&web_url, &organization, &state)?,
            manifest: manifest::build(&name, request.public, urls),
        })
    }

    async fn open_manifest_state(&self, state: Option<&str>, base_url: &str) -> Result<Object> {
        let opened = match state.filter(|s| !s.is_empty() && s.len() <= 4096) {
            Some(state) => self.main.overrides.codec().open(STATE_FIELD, state, base_url).await,
            None => None,
        };
        let claims = opened.and_then(|text| serde_json::from_str::<Object>(&text).ok());
        match claims.filter(|c| c.get("k").is_some_and(|k| k == STATE_KIND)) {
            Some(claims) if self.use_state(&claims).await? => Ok(claims),
            _ => Err(expired("Create GitHub App")),
        }
    }

    /// Handle GitHub's redirect after it created the App: exchange the code
    /// for the App's credentials and store them as the settings.
    pub async fn complete_manifest(
        &self,
        code: Option<&str>,
        state: Option<&str>,
        base_url: &str,
    ) -> Result<CreatedApp> {
        let claims = self.open_manifest_state(state, base_url).await?;
        let claim = |name: &str| claims.get(name).map(text).unwrap_or_default();
        if claim("r") != "true" && self.app_configured().await? {
            return Err(Error::Conflict(
                "a GitHub App was configured meanwhile; the new App was not stored (delete it on GitHub)".into(),
            ));
        }
        let code = code.filter(|c| !c.is_empty());
        let code = code.ok_or_else(|| Error::BadRequest("GitHub sent no manifest code".into()))?;
        let api_url = github_url(&claim("u"), DEFAULT_API_URL)?;
        let app = convert_manifest(&self.main.rest(Source::Ui, &api_url), code).await;
        let app = app.map_err(|e| Error::Upstream(e.to_string()))?;
        let (id, slug) = (text(&app["id"]), text(&app["slug"]));
        let secrets = ["pem", "webhook_secret", "client_secret"].map(|field| text(&app[field]));
        secrets.iter().for_each(|secret| masker().add(secret));
        let [private_key, webhook_secret, client_secret] = secrets;
        if [&id, &slug, &private_key, &webhook_secret].iter().any(|v| v.is_empty()) {
            return Err(Error::Upstream("GitHub's answer lacks the App's ID, slug, key or webhook secret".into()));
        }
        let update = GitHubSettingsRequest {
            app_id: Some(id.clone()),
            app_slug: Some(slug.clone()),
            client_id: Some(text(&app["client_id"])),
            api_url: Some(api_url),
            web_url: Some(claim("w")),
            kms_key_version: Some(String::new()),
            private_key: Some(SecretInput::typed(private_key)),
            webhook_secret: Some(SecretInput::typed(webhook_secret)),
            // Cleared when GitHub sent none: the old App's must not stay.
            client_secret: Some(SecretInput::typed(client_secret)),
        };
        let actor = claim("a");
        self.save(&update, Some(actor.as_str()).filter(|a| !a.is_empty())).await?;
        tracing::info!(app = slug, id, "GitHub App created from the manifest");
        Ok(CreatedApp { app_id: id, app_slug: slug })
    }
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;

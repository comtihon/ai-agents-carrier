//! Creating the App and connecting installations, by browser redirects.
//!
//! Both callbacks arrive without a carrier login. What proves that a super
//! admin started the flow is the `state`: signed (installation) or sealed with
//! KMS (App creation, when there is no App secret to sign with yet), valid for
//! an hour and only once.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::binding::url_host;
use carrier_net::mask::masker;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::api::{convert_manifest, user_sees_installation, AppApi, Installation};
use super::apps::check_name;
use super::installations::{apply_view, repository_names, Details, InstallationView};
use super::manifest::{self, CarrierUrls, ManifestRequest, ManifestStart};
use super::settings::{
    github_url, state_key, GitHub, GitHubConfig, GitHubSettingsRequest, DEFAULT_API_URL, DEFAULT_WEB_URL,
};
use super::tokens::Scope;
use crate::shared::http::ApiError;
use crate::shared::json::text;
use crate::shared::secrets::SecretInput;
use crate::shared::settings::Source;
use crate::shared::signature;

const STATE_TTL: i64 = 3600;
const STATE_FIELD: &str = "manifest_state";
const STATE_KIND: &str = "manifest";
const NAMED_STATE_KIND: &str = "named-manifest";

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

/// The App a manifest flow is about. It is in the sealed state, so that one
/// App's flow cannot store its key as another's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Target {
    Main,
    Named(String),
}

impl Target {
    pub fn named(name: &str) -> Result<Self> {
        check_name(name)?;
        Ok(Self::Named(name.to_owned()))
    }

    fn of(claims: &Object) -> Option<Self> {
        let claim = |name: &str| claims.get(name).and_then(Value::as_str);
        match (claim("k")?, claim("t")) {
            (STATE_KIND, None) => Some(Self::Main),
            (NAMED_STATE_KIND, Some(name)) => Self::named(name).ok(),
            _ => None,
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
        details.repositories = Vec::new();
        if !details.suspended {
            let all = Installation { tokens: Arc::clone(&tokens), scope: Scope::everything(id) };
            details.repositories = repository_names(&all.repositories().await.map_err(failed)?.into());
        }
        tracing::info!(installation = id, account = details.account, "GitHub installation stored");
        self.store_installation(id, details).await.map(Into::into)
    }

    async fn app_configured(&self, target: &Target) -> Result<bool> {
        match target {
            Target::Main => self.main.configured().await,
            Target::Named(name) => self.app(name).configured().await,
        }
    }

    /// Everything that could prevent storing the new App's key is checked
    /// before the App exists.
    pub(super) async fn can_create(&self, target: &Target, replace: bool, urls: &CarrierUrls) -> Result<()> {
        self.main.overrides.require_store()?;
        if !replace && self.app_configured(target).await? {
            return Err(Error::Conflict(match target {
                Target::Main => "a GitHub App is already configured; remove it first or replace it explicitly".into(),
                Target::Named(name) => format!("the GitHub App '{name}' is already configured; remove it first"),
            }));
        }
        if !self.main.can_store_keys() {
            return Err(Error::Invalid(
                "no key to encrypt secrets with is configured (GITHUB_SECRET_KMS_KEY / INTEGRATION_SECRET_KMS_KEY / \
                 INTEGRATION_SECRET_LOCAL_KEY), so the App's private key could not be stored; set one, or create the \
                 App by hand"
                    .into(),
            ));
        }
        if urls.base.trim().is_empty() {
            return Err(Error::Invalid("BASE_URL is not set: GitHub needs carrier's public URL".into()));
        }
        Ok(())
    }

    pub(super) async fn seal_manifest_state(
        &self,
        target: &Target,
        replace: bool,
        (api_url, web_url): &(String, String),
        urls: &CarrierUrls,
        actor: Option<&str>,
    ) -> Result<String> {
        let mut state = Self::new_state(actor);
        let kind = match target {
            Target::Main => STATE_KIND,
            Target::Named(name) => {
                state.insert("t".into(), json!(name));
                NAMED_STATE_KIND
            }
        };
        state.insert("k".into(), json!(kind));
        state.insert("r".into(), json!(replace));
        state.insert("w".into(), json!(web_url));
        state.insert("u".into(), json!(api_url));
        self.main.overrides.codec().seal(STATE_FIELD, &json!(state).to_string(), &urls.base).await
    }

    /// Begin "Create GitHub App".
    pub async fn start_manifest(
        &self,
        request: &ManifestRequest,
        urls: &CarrierUrls,
        actor: Option<&str>,
    ) -> Result<ManifestStart> {
        self.can_create(&Target::Main, request.replace, urls).await?;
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
        let addresses = (api_url, web_url);
        let state = self.seal_manifest_state(&Target::Main, request.replace, &addresses, urls, actor).await?;
        Ok(ManifestStart {
            post_url: manifest::new_app_url(&addresses.1, &organization, &state)?,
            manifest: manifest::build(&name, request.public, urls),
        })
    }

    async fn open_manifest_state(&self, state: Option<&str>, base_url: &str) -> Result<(Target, Object)> {
        let opened = match state.filter(|s| !s.is_empty() && s.len() <= 4096) {
            Some(state) => self.main.overrides.codec().open(STATE_FIELD, state, base_url).await,
            None => None,
        };
        let claims = opened.and_then(|text| serde_json::from_str::<Object>(&text).ok());
        match claims.and_then(|claims| Some((Target::of(&claims)?, claims))) {
            Some((target, claims)) if self.use_state(&claims).await? => Ok((target, claims)),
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
        let (target, claims) = self.open_manifest_state(state, base_url).await?;
        let claim = |name: &str| claims.get(name).map(text).unwrap_or_default();
        if claim("r") != "true" && self.app_configured(&target).await? {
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
        if [&id, &slug, &private_key].iter().any(|v| v.is_empty())
            || target == Target::Main && webhook_secret.is_empty()
        {
            return Err(Error::Upstream("GitHub's answer lacks the App's ID, slug, key or webhook secret".into()));
        }
        let update = GitHubSettingsRequest {
            app_id: Some(id.clone()),
            app_slug: Some(slug.clone()),
            api_url: Some(api_url),
            web_url: Some(claim("w")),
            kms_key_version: Some(String::new()),
            private_key: Some(SecretInput::typed(private_key)),
            ..GitHubSettingsRequest::default()
        };
        let actor = claim("a");
        let actor = Some(actor.as_str()).filter(|a| !a.is_empty());
        match &target {
            Target::Main => {
                let update = GitHubSettingsRequest {
                    client_id: Some(text(&app["client_id"])),
                    webhook_secret: Some(SecretInput::typed(webhook_secret)),
                    // Cleared when GitHub sent none: the old App's must not stay.
                    client_secret: Some(SecretInput::typed(client_secret)),
                    ..update
                };
                self.save(&update, actor).await?;
            }
            // It gets no events and signs nobody in.
            Target::Named(name) => self.app(name).save(&update, actor).await?,
        }
        tracing::info!(app = slug, id, ?target, "GitHub App created from the manifest");
        Ok(CreatedApp { app_id: id, app_slug: slug })
    }
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;

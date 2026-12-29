//! One brain: the global one, or a team's.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::{json, Error, Object, Result, Value};
use serde::{Deserialize, Serialize};

use super::brains::Shared;
use super::client::BrainClient;
use super::settings::{
    check_namespace, check_timeout, check_tool_prefix, check_url, server_of, AuthRequest, AuthSettings, BrainAuth,
    BrainDeployment, OAuthClient, API_KEY, CLIENT_SECRET, DEFAULT_NAMESPACE, DEFAULT_TIMEOUT, WAKE_SECRET,
};
use crate::shared::cache::Cached;
use crate::shared::http::{context, Status};
use crate::shared::secrets::SecretInput;
use crate::shared::settings::{IntegrationDoc, Overrides, SecretEdit, SettingsView, Source, CONFIG_TTL, STATUS_TTL};

const WHAT: &str = "the gbrain URL";
/// Id of the brain that belongs to no team.
pub(super) const GLOBAL: &str = "global";

/// Body of `PUT /integrations/gbrain` and `…/teams/{id}`. Absent fields keep
/// what is stored; a secret of `{"value": ""}` is cleared.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct BrainSettingsRequest {
    /// The MCP endpoint.
    pub url: Option<String>,
    /// Put in front of every tool name.
    pub tool_prefix: Option<String>,
    /// Slug namespace agents write under.
    pub write_namespace: Option<String>,
    /// Time limit of one call.
    pub timeout_seconds: Option<f64>,
    /// The static key.
    pub api_key: Option<SecretInput>,
    /// How to authenticate.
    pub auth: Option<AuthRequest>,
    /// Signs gbrain's wake pushes.
    pub wake_secret: Option<SecretInput>,
}

/// The team a brain belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TeamOf {
    pub id: String,
    pub name: Option<String>,
}

/// The settings page of a brain.
#[derive(Debug, Clone, Serialize)]
pub struct BrainView {
    url: String,
    tool_prefix: String,
    write_namespace: String,
    timeout_seconds: f64,
    auth: Value,
    client_secret_ref: Value,
    brain_id: String,
    allowed_internal_hosts: Vec<String>,
    write_prefixes_allowed: Vec<String>,
    grant_signing_key_set: bool,
    #[serde(flatten)]
    team: Option<TeamView>,
}

#[derive(Debug, Clone, Serialize)]
struct TeamView {
    team_id: String,
    team_name: Option<String>,
    inherits_global: bool,
}

/// The fields that are no secrets.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
struct Fields {
    url: String,
    tool_prefix: String,
    write_namespace: String,
    timeout_seconds: f64,
    auth: AuthSettings,
}

impl Default for Fields {
    fn default() -> Self {
        Self {
            url: String::new(),
            tool_prefix: String::new(),
            write_namespace: DEFAULT_NAMESPACE.into(),
            timeout_seconds: DEFAULT_TIMEOUT,
            auth: AuthSettings::ApiKey,
        }
    }
}

/// The settings in effect. Lives in memory only.
pub(super) struct Active {
    pub source: Source,
    pub client: BrainClient,
    pub write_namespace: String,
    pub wake_secret: String,
}

/// Settings and connection of one brain.
pub struct Brain {
    pub(super) team: Option<TeamOf>,
    deployment: Option<BrainDeployment>,
    shared: Arc<Shared>,
    overrides: Overrides,
    config: Cached<Option<Arc<Active>>>,
    status: Cached<Status>,
}

impl Brain {
    pub(super) fn new(team: Option<TeamOf>, deployment: Option<BrainDeployment>, shared: Arc<Shared>) -> Self {
        // A team's ciphertext names the team: it is useless to another one.
        let id = team.as_ref().map_or_else(|| "gbrain".to_owned(), |team| format!("gbrain:team:{}", team.id));
        let overrides = Overrides::new(id, shared.settings.clone(), shared.vault.clone());
        Self { team, deployment, shared, overrides, config: Cached::new(CONFIG_TTL), status: Cached::new(STATUS_TTL) }
    }

    /// `global`, or the id of its team.
    pub fn id(&self) -> &str {
        self.team.as_ref().map_or(GLOBAL, |team| &team.id)
    }

    /// For people.
    pub(super) fn name(&self) -> String {
        self.team.as_ref().map_or_else(|| "Default".into(), |t| t.name.clone().unwrap_or_else(|| t.id.clone()))
    }

    /// The gbrain server it is on: brains with the same one share its
    /// server-wide maintenance. `None` without usable settings.
    pub async fn server(&self) -> Option<String> {
        self.usable().await.map(|active| server_of(&active.client.url))
    }

    /// The settings in effect, `None` when the brain is not configured. A
    /// stored override that cannot be used is an error, never the
    /// deployment's settings.
    pub(super) async fn active(&self) -> Result<Option<Arc<Active>>> {
        self.config.get(|| self.resolve()).await
    }

    /// [`Self::active`], counting settings that cannot be used as none.
    pub(super) async fn usable(&self) -> Option<Arc<Active>> {
        self.active().await.unwrap_or_else(|error| {
            tracing::warn!(brain = self.id(), %error, "the gbrain settings cannot be used");
            None
        })
    }

    async fn resolve(&self) -> Result<Option<Arc<Active>>> {
        let refused = |error| Error::Unavailable(format!("gbrain: stored settings refused ({error})"));
        if self.overrides.is_off().await? {
            return Ok(None);
        }
        let stored = self.overrides.load().await?.filter(|doc| !doc.text("url").is_empty());
        let (source, settings) = match (stored, &self.deployment) {
            (Some(doc), _) => (Source::Ui, self.read(&doc).await.map_err(refused)?),
            (None, Some(deployment)) => (Source::Env, deployment.clone()),
            (None, None) => return Ok(None),
        };
        let client = BrainClient {
            http: self.shared.clients.of(source).clone(),
            url: settings.url,
            auth: settings.auth,
            tokens: Arc::clone(&self.shared.tokens),
            tool_prefix: settings.tool_prefix,
            timeout: settings.timeout,
        };
        let BrainDeployment { write_namespace, wake_secret, .. } = settings;
        Ok(Some(Arc::new(Active { source, client, write_namespace, wake_secret })))
    }

    /// An override with its secrets. The addresses are checked again: the
    /// operator may have withdrawn a host since they were saved.
    async fn read(&self, doc: &IntegrationDoc) -> Result<BrainDeployment> {
        let fields: Fields = doc.parse().map_err(|e| Error::Invalid(e.to_string()))?;
        let url = check_url(WHAT, &fields.url, &self.shared.egress)?;
        let codec = self.overrides.codec();
        let auth = match fields.auth.checked(&self.shared.egress)? {
            AuthSettings::ApiKey => BrainAuth::ApiKey(codec.reveal(API_KEY, &doc.secret(API_KEY), &url).await?),
            AuthSettings::ClientCredentials { token_url, client_id, scope, auth_method } => {
                let client_secret = codec.reveal(CLIENT_SECRET, &doc.secret(CLIENT_SECRET), &token_url).await?;
                let method = auth_method;
                BrainAuth::ClientCredentials(OAuthClient { token_url, client_id, client_secret, scope, method })
            }
        };
        Ok(BrainDeployment {
            auth,
            tool_prefix: fields.tool_prefix,
            write_namespace: check_namespace(&fields.write_namespace)?,
            timeout: Duration::try_from_secs_f64(fields.timeout_seconds).map_err(|e| Error::Invalid(e.to_string()))?,
            wake_secret: codec.reveal(WAKE_SECRET, &doc.secret(WAKE_SECRET), &url).await?,
            url,
        })
    }

    /// Calls with the settings in effect.
    pub async fn client(&self) -> Result<BrainClient> {
        match self.active().await? {
            Some(active) => Ok(active.client.clone()),
            None => Err(self.overrides.missing(&format!("gbrain brain '{}'", self.id())).await),
        }
    }

    /// Whether gbrain answers. Kept for a short while.
    pub async fn status(&self) -> Status {
        let probe = || async {
            Ok::<_, Error>(match self.active().await {
                Ok(Some(active)) => active.client.status().await,
                Ok(None) => Status::not_configured(),
                Err(error) => Status::unavailable(error),
            })
        };
        self.status.get(probe).await.unwrap_or_else(Status::unavailable)
    }

    /// Whether an administrator turned gbrain off, for every team.
    pub async fn is_off(&self) -> Result<bool> {
        self.overrides.is_off().await
    }

    pub(super) async fn turn(&self, on: bool, actor: Option<&str>) -> Result<()> {
        self.overrides.turn(on, actor).await
    }

    /// Where its settings come from, also while gbrain is off.
    pub async fn source(&self) -> Result<Option<Source>> {
        let stored = self.overrides.load().await?.filter(|doc| !doc.text("url").is_empty());
        Ok(stored.map(|_| Source::Ui).or_else(|| self.deployment.as_ref().map(|_| Source::Env)))
    }

    /// Whether anything is configured, usable or not.
    pub(super) async fn is_set(&self) -> Result<bool> {
        if self.is_off().await? {
            return Ok(false);
        }
        if self.deployment.is_some() {
            return Ok(true);
        }
        Ok(self.overrides.load().await?.is_some_and(|doc| !doc.text("url").is_empty()))
    }

    pub(super) fn is_deployed(&self) -> bool {
        self.deployment.is_some()
    }

    /// What an update starts from: the override, else the deployment.
    fn fields(&self, doc: Option<&IntegrationDoc>) -> Fields {
        match (doc, &self.deployment) {
            (Some(doc), _) => doc.parse().unwrap_or_default(),
            (None, Some(deployment)) => Fields {
                url: deployment.url.clone(),
                tool_prefix: deployment.tool_prefix.clone(),
                write_namespace: deployment.write_namespace.clone(),
                timeout_seconds: deployment.timeout.as_secs_f64(),
                auth: AuthSettings::of(&deployment.auth),
            },
            (None, None) => Fields::default(),
        }
    }

    /// The settings page.
    pub async fn describe(&self) -> Result<SettingsView<BrainView>> {
        let doc = self.overrides.load().await?;
        let fields = self.fields(doc.as_ref());
        let deployed = self.deployment.as_ref().map(BrainDeployment::deployed);
        let secrets = [API_KEY, WAKE_SECRET, CLIENT_SECRET];
        let mut view = self.overrides.view(doc.as_ref(), deployed.as_deref(), &secrets, (), self.status().await);
        // The page shows the client secret inside `auth`.
        let client_secret = view.secrets.remove(CLIENT_SECRET).unwrap_or_default();
        let client_secret_ref = view.secrets.remove(&format!("{CLIENT_SECRET}_ref")).unwrap_or_default();
        let mut auth = json!(fields.auth);
        if fields.auth != AuthSettings::ApiKey {
            auth[CLIENT_SECRET] = client_secret;
        }
        let inherits_global = view.source.is_none();
        let team = self.team.clone().map(|team| TeamView { team_id: team.id, team_name: team.name, inherits_global });
        Ok(view.with_fields(BrainView {
            url: fields.url,
            tool_prefix: fields.tool_prefix,
            write_namespace: fields.write_namespace,
            timeout_seconds: fields.timeout_seconds,
            auth,
            client_secret_ref,
            brain_id: self.id().to_owned(),
            allowed_internal_hosts: self.shared.egress.allowed_internal_hosts.clone(),
            write_prefixes_allowed: self.shared.config.write_prefixes_allowed.clone(),
            grant_signing_key_set: self.shared.config.grant_signing_key_set,
            team,
        }))
    }

    /// Store or change the override. A first override of deployment settings
    /// starts from what is no secret in them.
    pub async fn save(&self, update: &BrainSettingsRequest, actor: Option<&str>) -> Result<()> {
        self.overrides.require_store()?;
        let egress = &self.shared.egress;
        let current = self.overrides.load().await?;
        let deployed = self.deployment.as_ref().map(BrainDeployment::deployed).unwrap_or_default();
        let old = self.fields(current.as_ref());

        let url = check_url(WHAT, update.url.as_deref().unwrap_or(&old.url), egress)?;
        let auth = update.auth.as_ref().map_or_else(|| old.auth.clone(), AuthRequest::settings).checked(egress)?;
        let mut fields = Object::from_iter([
            ("url".to_owned(), json!(url)),
            (
                "tool_prefix".to_owned(),
                json!(check_tool_prefix(update.tool_prefix.as_deref().unwrap_or(&old.tool_prefix))?),
            ),
            (
                "write_namespace".to_owned(),
                json!(check_namespace(update.write_namespace.as_deref().unwrap_or(&old.write_namespace))?),
            ),
            (
                "timeout_seconds".to_owned(),
                json!(check_timeout(update.timeout_seconds.unwrap_or(old.timeout_seconds))?),
            ),
            ("auth".to_owned(), json!(auth)),
        ]);
        let edit = |field, input| SecretEdit { field, input, deployed: deployed.contains(&field) };
        let edits = [edit(API_KEY, update.api_key.as_ref()), edit(WAKE_SECRET, update.wake_secret.as_ref())];
        self.overrides.merge_secrets(&mut fields, &edits, current.as_ref(), (&old.url, &url)).await?;
        if auth != AuthSettings::ApiKey {
            // It goes to the token endpoint, so that is what it is bound to.
            let typed = update.auth.as_ref().and_then(|auth| auth.client_secret.as_ref());
            let hosts = (old.auth.token_url(), auth.token_url());
            let edits = [edit(CLIENT_SECRET, typed)];
            let merged = self.overrides.merge_secrets(&mut fields, &edits, current.as_ref(), hosts).await;
            merged.map_err(|error| context("auth", error))?;
            if !fields.contains_key(CLIENT_SECRET) {
                return Err(Error::Invalid("auth: client_credentials needs a client_secret".into()));
            }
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

    pub(super) async fn invalidate(&self) {
        self.config.clear().await;
        self.status.clear().await;
    }
}

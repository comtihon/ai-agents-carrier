//! What a brain's settings may be.

use std::time::Duration;

use carrier_core::{Error, Result};
use carrier_net::egress::{host_matches, EgressPolicy};
use regex::Regex;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::shared::secrets::SecretInput;
use crate::shared::settings::has_extras;

/// Slug namespace agents write under unless configured otherwise.
pub(super) const DEFAULT_NAMESPACE: &str = "carrier";
pub(super) const DEFAULT_TIMEOUT: f64 = 15.0;

/// How a client authenticates at the token endpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenAuthMethod {
    /// HTTP Basic.
    #[default]
    ClientSecretBasic,
    /// In the form.
    ClientSecretPost,
}

/// Carrier as an OAuth client of gbrain.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct OAuthClient {
    /// The token endpoint.
    pub token_url: String,
    /// Client id.
    pub client_id: String,
    /// Client secret.
    pub client_secret: String,
    /// Scopes, separated by spaces; empty = the client's default.
    pub scope: String,
    /// How the secret is sent.
    pub method: TokenAuthMethod,
}

impl std::hash::Hash for TokenAuthMethod {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (*self as u8).hash(state);
    }
}

impl std::fmt::Debug for OAuthClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthClient").field("client_id", &self.client_id).finish_non_exhaustive()
    }
}

/// How carrier authenticates to gbrain.
#[derive(Clone)]
pub enum BrainAuth {
    /// A static key; empty = none.
    ApiKey(String),
    /// Short-lived tokens.
    ClientCredentials(OAuthClient),
}

/// A brain configured by the deployment: `GBRAIN_*`, or an entry of
/// `GBRAIN_TEAMS`.
#[derive(Clone)]
pub struct BrainDeployment {
    /// The MCP endpoint.
    pub url: String,
    /// Authentication.
    pub auth: BrainAuth,
    /// Put in front of every tool name.
    pub tool_prefix: String,
    /// Slug namespace agents write under; empty = `carrier`.
    pub write_namespace: String,
    /// Time limit of one call; zero = 15 s.
    pub timeout: Duration,
    /// Signs gbrain's wake pushes; empty = they are refused.
    pub wake_secret: String,
}

impl BrainDeployment {
    pub(super) fn checked(mut self) -> Result<Self> {
        self.url = self.url.trim().to_owned();
        if self.url.is_empty() {
            return Err(Error::Invalid("it has no url".into()));
        }
        self.tool_prefix = check_tool_prefix(&self.tool_prefix)?;
        self.write_namespace = check_namespace(&self.write_namespace)?;
        if self.timeout.is_zero() {
            self.timeout = Duration::from_secs_f64(DEFAULT_TIMEOUT);
        }
        if let BrainAuth::ClientCredentials(client) = &mut self.auth {
            // The deployment may name any host, unlike the UI.
            client.token_url = client.token_url.trim().to_owned();
            if !["https://", "http://"].iter().any(|scheme| client.token_url.starts_with(scheme)) {
                return Err(Error::Invalid("auth: client_credentials needs an http(s) token_url".into()));
            }
            client.client_id = check_client_id(&client.client_id)?;
            client.scope = check_scope(&client.scope)?;
        }
        Ok(self)
    }

    /// Like [`Self::checked`]; a team's time limit has the bounds of the UI.
    pub(super) fn checked_team(self) -> Result<Self> {
        let checked = self.checked()?;
        check_timeout(checked.timeout.as_secs_f64())?;
        Ok(checked)
    }

    /// The secrets it sets.
    pub(super) fn deployed(&self) -> Vec<&'static str> {
        let (key, client) = match &self.auth {
            BrainAuth::ApiKey(key) => (key.as_str(), ""),
            BrainAuth::ClientCredentials(client) => ("", client.client_secret.as_str()),
        };
        let set = [(API_KEY, key), (CLIENT_SECRET, client), (WAKE_SECRET, &self.wake_secret)];
        set.into_iter().filter(|(_, value)| !value.trim().is_empty()).map(|(name, _)| name).collect()
    }
}

pub(super) const API_KEY: &str = "api_key";
pub(super) const CLIENT_SECRET: &str = "client_secret";
pub(super) const WAKE_SECRET: &str = "wake_secret";

/// The part of the authentication that is no secret, as stored and shown.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum AuthSettings {
    #[default]
    ApiKey,
    ClientCredentials {
        #[serde(default)]
        token_url: String,
        #[serde(default)]
        client_id: String,
        #[serde(default)]
        scope: String,
        #[serde(default)]
        auth_method: TokenAuthMethod,
    },
}

impl AuthSettings {
    pub fn of(auth: &BrainAuth) -> Self {
        match auth {
            BrainAuth::ApiKey(_) => Self::ApiKey,
            BrainAuth::ClientCredentials(client) => Self::ClientCredentials {
                token_url: client.token_url.clone(),
                client_id: client.client_id.clone(),
                scope: client.scope.clone(),
                auth_method: client.method,
            },
        }
    }

    /// Where the client secret is sent.
    pub fn token_url(&self) -> &str {
        match self {
            Self::ApiKey => "",
            Self::ClientCredentials { token_url, .. } => token_url,
        }
    }

    /// Authentication typed into the UI.
    pub fn checked(self, egress: &EgressPolicy) -> Result<Self> {
        let Self::ClientCredentials { token_url, client_id, scope, auth_method } = self else { return Ok(self) };
        let client_id = check_client_id(&client_id)?;
        let scope = check_scope(&scope)?;
        let token_url = check_url("auth token_url", &token_url, egress)?;
        Ok(Self::ClientCredentials { token_url, client_id, scope, auth_method })
    }
}

fn check_client_id(id: &str) -> Result<String> {
    let id = id.trim();
    if id.is_empty() || id.len() > 256 {
        return Err(Error::Invalid("auth: client_credentials needs a client_id".into()));
    }
    Ok(id.to_owned())
}

fn check_scope(scope: &str) -> Result<String> {
    let scope = scope.split_whitespace().collect::<Vec<_>>().join(" ");
    if scope.len() > 512 {
        return Err(Error::Invalid("auth scope: at most 512 characters".into()));
    }
    Ok(scope)
}

/// `auth.type` of a settings request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthType {
    /// A static key.
    #[default]
    ApiKey,
    /// OAuth.
    ClientCredentials,
}

/// `auth` of a settings request.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuthRequest {
    /// The rest matters for `client_credentials` only.
    #[serde(rename = "type")]
    pub kind: AuthType,
    /// The token endpoint.
    pub token_url: Option<String>,
    /// Client id.
    pub client_id: Option<String>,
    /// Scopes, separated by spaces.
    pub scope: Option<String>,
    /// How the secret is sent.
    pub auth_method: Option<TokenAuthMethod>,
    /// Left out: the stored one is kept, unless the token host changed.
    pub client_secret: Option<SecretInput>,
}

impl AuthRequest {
    pub(super) fn settings(&self) -> AuthSettings {
        match self.kind {
            AuthType::ApiKey => AuthSettings::ApiKey,
            AuthType::ClientCredentials => AuthSettings::ClientCredentials {
                token_url: self.token_url.clone().unwrap_or_default(),
                client_id: self.client_id.clone().unwrap_or_default(),
                scope: self.scope.clone().unwrap_or_default(),
                auth_method: self.auth_method.unwrap_or_default(),
            },
        }
    }
}

/// An address typed into the UI. `what` starts the error text.
pub(super) fn check_url(what: &str, url: &str, egress: &EgressPolicy) -> Result<String> {
    let text = url.trim();
    let invalid = |why: &str| Err(Error::Invalid(format!("{what} {why}")));
    if text.is_empty() {
        return invalid("is required");
    }
    let Ok(parsed) = Url::parse(text) else { return invalid("is not a valid URL") };
    let host = parsed.host_str().unwrap_or_default();
    if !matches!(parsed.scheme(), "http" | "https") || host.is_empty() {
        return invalid("must be an http(s) URL with a host");
    }
    if has_extras(&parsed) {
        return invalid("must not carry credentials, a query or a fragment (put the key in the API key field)");
    }
    if parsed.scheme() == "http" && !host_matches(host, &egress.allowed_internal_hosts) {
        return invalid(&format!(
            "may use http only for hosts in EGRESS_ALLOWED_INTERNAL_HOSTS ({host} is not one); use https"
        ));
    }
    egress.check_url_text(&parsed).map_err(|error| Error::Invalid(format!("{what}: {error}")))?;
    Ok(text.to_owned())
}

/// Host, port and path of a checked URL in one spelling. Other names of a host
/// (DNS aliases, its address, a proxy) cannot be recognised.
pub(super) fn server_of(url: &str) -> String {
    let Ok(parsed) = Url::parse(url.trim()) else { return url.trim().to_owned() };
    let host = parsed.host_str().unwrap_or_default().trim_end_matches('.');
    let host = if matches!(host, "127.0.0.1" | "[::1]") { "localhost" } else { host };
    let port = parsed.port_or_known_default().unwrap_or_default();
    format!("{host}:{port}{}", parsed.path().trim_end_matches('/'))
}

fn matches(pattern: &str, text: &str) -> Result<bool> {
    Ok(Regex::new(pattern).map_err(Error::internal)?.is_match(text))
}

pub(super) fn check_tool_prefix(prefix: &str) -> Result<String> {
    let prefix = prefix.trim();
    if !matches(r"^[A-Za-z0-9_.-]{0,32}$", prefix)? {
        return Err(Error::Invalid("tool prefix: up to 32 letters, digits, '_', '.' or '-'".into()));
    }
    Ok(prefix.to_owned())
}

pub(super) fn check_namespace(namespace: &str) -> Result<String> {
    let namespace = namespace.trim().trim_matches('/');
    if namespace.is_empty() {
        return Ok(DEFAULT_NAMESPACE.to_owned());
    }
    if !matches(r"^[A-Za-z0-9][A-Za-z0-9_-]{0,63}(/[A-Za-z0-9][A-Za-z0-9_-]{0,63}){0,3}$", namespace)? {
        let message = "write namespace: one to four path segments of letters, digits, '_' or '-'";
        return Err(Error::Invalid(message.into()));
    }
    Ok(namespace.to_owned())
}

pub(super) fn check_timeout(seconds: f64) -> Result<f64> {
    if (1.0..=120.0).contains(&seconds) {
        return Ok(seconds);
    }
    Err(Error::Invalid("timeout: between 1 and 120 seconds".into()))
}

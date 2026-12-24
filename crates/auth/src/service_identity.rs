//! Carrier's own OAuth2 identities: access tokens by the JWT bearer grant
//! (RFC 7523).

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::ServiceIdentity;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::egress::check_service_identity_target;
use carrier_net::jws::{Jws, RsaSigner};
use carrier_net::{HttpClient, TokenCache};
use chrono::Utc;

/// Name of the identity used when a call names none.
pub const DEFAULT_IDENTITY: &str = "default";

const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const ASSERTION_TTL_SECONDS: i64 = 300;
const REFRESH_BEFORE: Duration = Duration::from_secs(60);
/// When the answer does not say how long the token lives.
const DEFAULT_TTL: Duration = Duration::from_secs(3600);
const TIMEOUT: Duration = Duration::from_secs(30);

/// One identity, as the deployment configures it.
#[derive(Clone, Default)]
pub struct IdentityConfig {
    pub name: String,
    pub token_url: String,
    pub client_id: String,
    pub audience: String,
    pub scopes: String,
    pub key_id: Option<String>,
    /// PEM of the RSA key.
    pub private_key: Option<String>,
}

impl std::fmt::Debug for IdentityConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityConfig").field("name", &self.name).finish_non_exhaustive()
    }
}

impl IdentityConfig {
    /// `field` as the deployment sets it.
    fn setting(&self, field: &str) -> String {
        if self.name == DEFAULT_IDENTITY {
            return format!("{field} (SERVICE_AUTH_{})", field.to_uppercase());
        }
        field.to_owned()
    }

    fn problem(&self) -> Option<String> {
        let key = self.private_key.as_deref().unwrap_or_default();
        let fields = [
            ("token_url", self.token_url.as_str()),
            ("client_id", &self.client_id),
            ("audience", &self.audience),
            ("private_key", key),
        ];
        let missing: Vec<_> =
            fields.iter().filter(|(_, v)| v.trim().is_empty()).map(|(name, _)| self.setting(name)).collect();
        (!missing.is_empty())
            .then(|| format!("Service identity '{}' is incomplete — missing: {}", self.name, missing.join(", ")))
    }
}

/// Mints and caches the tokens of every identity.
pub struct ServiceIdentities {
    http: HttpClient,
    /// `None`: the feature is off.
    identities: Option<BTreeMap<String, IdentityConfig>>,
    default: Option<String>,
    allowed_hosts: Vec<String>,
    tokens: TokenCache<String>,
}

fn unavailable(why: impl Into<String>) -> Error {
    Error::Unavailable(why.into())
}

impl ServiceIdentities {
    /// `identities`: `None` when service authentication is switched off.
    /// `default`: the identity for calls that name none; without it, the one
    /// called `default` or the only one. Tokens go to `allowed_hosts` only.
    pub fn new(
        http: HttpClient,
        identities: Option<Vec<IdentityConfig>>,
        default: Option<String>,
        allowed_hosts: Vec<String>,
    ) -> Self {
        Self {
            http,
            identities: identities.map(|all| all.into_iter().map(|i| (i.name.clone(), i)).collect()),
            default: default.filter(|d| !d.is_empty()),
            allowed_hosts,
            tokens: TokenCache::new(REFRESH_BEFORE),
        }
    }

    /// Every problem that would only show with the first call.
    pub fn validate(&self) -> Result<()> {
        let Some(identities) = &self.identities else { return Ok(()) };
        if identities.is_empty() {
            return Err(unavailable(
                "Service authentication is enabled but no identity is configured — set SERVICE_AUTH_IDENTITIES, or \
                 the SERVICE_AUTH_TOKEN_URL / _CLIENT_ID / _PRIVATE_KEY / _AUDIENCE set.",
            ));
        }
        let problems: Vec<_> = identities.values().filter_map(IdentityConfig::problem).collect();
        if problems.is_empty() {
            Ok(())
        } else {
            Err(unavailable(problems.join("; ")))
        }
    }

    /// Names of the configured identities.
    pub fn names(&self) -> Vec<&str> {
        self.identities.iter().flat_map(BTreeMap::keys).map(String::as_str).collect()
    }

    /// The identity `name` stands for and why it cannot be used, if so. Mints
    /// nothing.
    pub fn describe(&self, name: Option<&str>) -> Result<(&IdentityConfig, Option<String>)> {
        let identities = self.identities.as_ref().ok_or_else(|| {
            unavailable(
                "Service authentication is disabled — set SERVICE_AUTH_ENABLED=true to use service identity for \
                 outbound calls.",
            )
        })?;
        let names = || identities.keys().map(String::as_str).collect::<Vec<_>>().join(", ");
        let name = name.filter(|n| !n.is_empty());
        let found = match name.or(self.default.as_deref()) {
            Some(name) => identities.get(name).ok_or_else(|| {
                let available =
                    if identities.is_empty() { String::new() } else { format!(" — available: {}", names()) };
                unavailable(format!("No service identity named '{name}' is configured{available}"))
            })?,
            None => match (identities.get(DEFAULT_IDENTITY), identities.len()) {
                (Some(default), _) => default,
                (None, 1) => identities.values().next().ok_or_else(|| unavailable("no identity"))?,
                (None, 0) => {
                    return Err(unavailable("Service authentication is enabled but no identity is configured"))
                }
                (None, _) => {
                    return Err(unavailable(format!(
                        "Several service identities are configured and none is the default — name one of {} on the \
                         call, or set SERVICE_AUTH_DEFAULT_IDENTITY.",
                        names()
                    )))
                }
            },
        };
        Ok((found, found.problem()))
    }

    /// An access token of `identity`. The caller must have checked where it is
    /// sent; prefer [`ServiceIdentity::token`], which does.
    pub async fn token_for(&self, identity: Option<&str>) -> Result<String> {
        let (config, problem) = self.describe(identity)?;
        if let Some(problem) = problem {
            return Err(unavailable(problem));
        }
        self.tokens.get(config.name.clone(), || self.request(config)).await
    }

    async fn request(&self, identity: &IdentityConfig) -> Result<(String, Duration)> {
        let url = &identity.token_url;
        let form = [("grant_type", GRANT_TYPE), ("assertion", &assertion(identity)?), ("scope", &identity.scopes)];
        let request = self.http.request(reqwest::Method::POST, url).timeout(TIMEOUT).form(&form);
        let response = self.http.send(request).await?;
        let status = response.status();
        let body = response.text().await.map_err(|_| Error::Upstream(format!("{url} sent an unreadable answer")))?;
        if !status.is_success() {
            let start: String = body.chars().take(500).collect();
            return Err(Error::Upstream(format!(
                "Service token request rejected by {url} (status={}): {start}",
                status.as_u16()
            )));
        }
        let answer: Object = serde_json::from_str(&body)
            .map_err(|_| Error::Upstream(format!("Service token endpoint {url} returned a non-JSON response")))?;
        let token = answer.get("access_token").and_then(Value::as_str).filter(|t| !t.is_empty());
        let token =
            token.ok_or_else(|| Error::Upstream(format!("Service token endpoint {url} returned no access_token")))?;
        Ok((token.to_owned(), lifetime(&answer, token)))
    }
}

fn assertion(identity: &IdentityConfig) -> Result<String> {
    let invalid = |error: Error| {
        unavailable(format!(
            "Failed to sign the client assertion for identity '{}' — check that {} holds a valid PEM RSA private \
             key: {error}",
            identity.name,
            identity.setting("private_key")
        ))
    };
    let mut header = Object::new();
    if let Some(key_id) = identity.key_id.as_deref().filter(|k| !k.is_empty()) {
        header.insert("kid".into(), key_id.into());
    }
    let now = Utc::now().timestamp();
    let claims = json!({
        "iss": identity.client_id,
        "sub": identity.client_id,
        "aud": identity.audience,
        "iat": now,
        "exp": now + ASSERTION_TTL_SECONDS,
    });
    let signer = RsaSigner::from_pem(identity.private_key.as_deref().unwrap_or_default()).map_err(invalid)?;
    signer.sign(header, &claims).map_err(invalid)
}

/// From `expires_in` (a number, some servers send a string), else the token's
/// own `exp`.
fn lifetime(answer: &Object, token: &str) -> Duration {
    let positive = |seconds: f64| (seconds > 0.0).then(|| Duration::try_from_secs_f64(seconds).ok()).flatten();
    let stated = answer.get("expires_in").and_then(|v| v.as_f64().or_else(|| v.as_str()?.trim().parse().ok()));
    let own = || {
        let exp = Jws::parse(token)?.unverified_claims().get("exp")?.as_f64()?;
        positive(exp - Utc::now().timestamp() as f64)
    };
    stated.and_then(positive).or_else(own).unwrap_or(DEFAULT_TTL)
}

#[async_trait]
impl ServiceIdentity for ServiceIdentities {
    async fn token(&self, identity: Option<&str>, url: &str) -> Result<String> {
        check_service_identity_target(url, &self.allowed_hosts)?;
        self.token_for(identity).await
    }
}

#[cfg(test)]
#[path = "service_identity_tests.rs"]
mod tests;

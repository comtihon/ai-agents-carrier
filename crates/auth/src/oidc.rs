//! Validation of users' access tokens.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use carrier_core::{Error, Object, Result, Value};
use carrier_net::jws::{self, Algorithm, Jws, VerifyingKey};
use carrier_net::HttpClient;
use chrono::Utc;
use tokio::sync::{Mutex, RwLock};
use tokio::time::Instant;

use crate::cache::ExpiringMap;

/// The identity provider, as the deployment configures it.
#[derive(Debug, Clone, Default)]
pub struct OidcConfig {
    /// `iss` a token must carry; also where missing URLs are derived from.
    pub issuer: Option<String>,
    /// `None`: read from the issuer's discovery document.
    pub jwks_url: Option<String>,
    /// A token needs one of these in `aud`. Empty: not checked.
    pub audience: Vec<String>,
    /// Accepted signature algorithms. Empty: RS256.
    pub algorithms: Vec<String>,
    /// `None`: `<issuer>/oidc/v1/userinfo`.
    pub userinfo_url: Option<String>,
    /// Add userinfo claims (groups, email) to those of a validated JWT.
    pub enrich: bool,
}

const KEYS_TTL: Duration = Duration::from_secs(24 * 3600);
/// Tokens with an unknown key id make carrier fetch the keys at most this often.
const REFETCH_AFTER: Duration = Duration::from_secs(30);
const USERINFO_TTL: Duration = Duration::from_secs(300);
const USERINFO_TIMEOUT: Duration = Duration::from_secs(5);
/// Tolerated clock difference for `nbf`. None for `exp`: clients refresh early.
const LEEWAY_SECONDS: f64 = 30.0;

/// Claims only the token's signature vouches for; userinfo never sets them.
const SIGNED_ONLY: [&str; 11] = ["iss", "sub", "aud", "azp", "exp", "nbf", "iat", "jti", "client_id", "scope", "scp"];

struct Keys {
    by_id: HashMap<String, VerifyingKey>,
    fetched_at: Instant,
}

/// Validates bearer tokens: JWTs with the provider's keys, opaque ones by
/// asking its userinfo endpoint.
pub struct TokenValidator {
    http: HttpClient,
    config: OidcConfig,
    algorithms: Vec<Algorithm>,
    keys: RwLock<Option<Keys>>,
    /// When the last fetch was tried; held while one is under way.
    fetching: Mutex<Option<Instant>>,
    userinfo: ExpiringMap<Vec<u8>, Arc<Object>>,
}

fn rejected(why: impl Into<String>) -> Error {
    Error::Unauthorized(why.into())
}

fn set(text: &Option<String>) -> Option<&str> {
    text.as_deref().map(str::trim).filter(|t| !t.is_empty())
}

impl TokenValidator {
    /// `http` may reach the provider ([`HttpClient::trusted`]: its address is
    /// the deployment's choice).
    pub fn new(http: HttpClient, mut config: OidcConfig) -> Result<Self> {
        if set(&config.jwks_url).is_none() && set(&config.issuer).is_none() {
            return Err(Error::Invalid("OAUTH_JWKS_URL or OAUTH_ISSUER is needed to validate tokens".into()));
        }
        config.audience = config.audience.iter().flat_map(|a| a.split(',')).map(|a| a.trim().to_owned()).collect();
        config.audience.retain(|a| !a.is_empty());
        let names = if config.algorithms.is_empty() { vec!["RS256".to_owned()] } else { config.algorithms.clone() };
        let parse = |name: &String| match Algorithm::parse(name.trim()) {
            // A shared secret cannot come from a public key set.
            Some(Algorithm::HS256) | None => Err(Error::Invalid(format!(
                "OAUTH_ALGORITHMS: '{name}' is not supported (use RS256, RS384, RS512 or ES256)"
            ))),
            Some(algorithm) => Ok(algorithm),
        };
        let algorithms = names.iter().map(parse).collect::<Result<_>>()?;
        Ok(Self {
            http,
            config,
            algorithms,
            keys: RwLock::new(None),
            fetching: Mutex::new(None),
            userinfo: ExpiringMap::new(10_000),
        })
    }

    /// The claims of a valid token. [`Error::Unauthorized`] says why it is not
    /// one; [`Error::Unavailable`] that the provider could not be asked.
    pub async fn validate(&self, token: &str) -> Result<Object> {
        // It is sent on in a header below, which cannot carry these.
        if !token.bytes().all(|b| (0x20..0x7f).contains(&b)) {
            return Err(rejected("Invalid token: non-ASCII characters in bearer token"));
        }
        if token.trim().is_empty() {
            return Err(rejected("Invalid token: empty bearer token"));
        }
        let Some(jwt) = Jws::parse(token) else {
            return self.introspect(token).await;
        };
        let claims = self.verify(jwt).await?;
        if self.config.enrich {
            return Ok(self.enriched(token, claims).await);
        }
        Ok(claims)
    }

    async fn verify(&self, jwt: Jws<'_>) -> Result<Object> {
        let kid = jwt.header_str("kid").filter(|k| !k.is_empty());
        let kid = kid.ok_or_else(|| rejected("KID not found in token header"))?.to_owned();
        if !jwt.algorithm().is_some_and(|a| self.algorithms.contains(&a)) {
            return Err(rejected("Invalid token: The specified alg value is not allowed"));
        }
        let key = self.key(&kid).await?;
        let claims = jwt.verify(&key).ok_or_else(|| rejected("Invalid token: Signature verification failed"))?;
        self.check_claims(&claims)?;
        Ok(claims)
    }

    fn check_claims(&self, claims: &Object) -> Result<()> {
        let now = Utc::now().timestamp() as f64;
        let time = |name: &str| claims.get(name).map(|v| v.as_f64().ok_or(()));
        match time("exp") {
            Some(Ok(exp)) if exp > now => {}
            Some(Ok(_)) => return Err(rejected("Token has expired")),
            _ => return Err(rejected("Invalid token: Token is missing the \"exp\" claim")),
        }
        match time("nbf") {
            None => {}
            Some(Ok(nbf)) if nbf <= now + LEEWAY_SECONDS => {}
            Some(_) => return Err(rejected("Invalid token: The token is not yet valid (nbf)")),
        }
        if let Some(issuer) = set(&self.config.issuer) {
            if claims.get("iss").and_then(Value::as_str) != Some(issuer) {
                return Err(rejected("Invalid token: Invalid issuer"));
            }
        }
        if !self.config.audience.is_empty() {
            let accepted = |a: &Value| a.as_str().is_some_and(|a| self.config.audience.iter().any(|own| own == a));
            let matches = match claims.get("aud") {
                Some(Value::Array(all)) => all.iter().any(accepted),
                Some(one) => accepted(one),
                None => false,
            };
            if !matches {
                return Err(rejected("Invalid token: Audience doesn't match"));
            }
        }
        Ok(())
    }

    /// The key `kid`, fetching the key set when it is old or does not have it.
    async fn key(&self, kid: &str) -> Result<VerifyingKey> {
        let known = |keys: &Option<Keys>| {
            let keys = keys.as_ref()?;
            let key = keys.by_id.get(kid).cloned()?;
            Some((key, keys.fetched_at.elapsed() < KEYS_TTL))
        };
        if let Some((key, true)) = known(&*self.keys.read().await) {
            return Ok(key);
        }
        let mut last_try = self.fetching.lock().await;
        // Whoever held the lock may have fetched it.
        let current = known(&*self.keys.read().await);
        if let Some((key, true)) = current {
            return Ok(key);
        }
        if last_try.is_none_or(|at| at.elapsed() >= REFETCH_AFTER) {
            *last_try = Some(Instant::now());
            match self.fetch_keys().await {
                // The set is replaced: a key the provider withdrew is void.
                Ok(by_id) => *self.keys.write().await = Some(Keys { by_id, fetched_at: Instant::now() }),
                Err(error) => {
                    tracing::error!(%error, "cannot fetch the identity provider's keys");
                    // The provider being down must not log everyone out.
                    return current.map(|(key, _)| key).ok_or(error);
                }
            }
        } else if self.keys.read().await.is_none() {
            return Err(Error::Unavailable("Failed to fetch JWKS".into()));
        }
        let found = known(&*self.keys.read().await);
        found.map(|(key, _)| key).ok_or_else(|| rejected(format!("No matching key found for KID: {kid}")))
    }

    async fn fetch_keys(&self) -> Result<HashMap<String, VerifyingKey>> {
        let url = match set(&self.config.jwks_url) {
            Some(url) => url.to_owned(),
            None => {
                let issuer = set(&self.config.issuer).unwrap_or_default().trim_end_matches('/');
                let document = self.get_json(&format!("{issuer}/.well-known/openid-configuration")).await?;
                let url = document.get("jwks_uri").and_then(Value::as_str);
                url.ok_or_else(|| Error::Unavailable("the issuer's discovery document has no jwks_uri".into()))?
                    .to_owned()
            }
        };
        let set = self.get_json(&url).await?;
        let keys = set.get("keys").and_then(Value::as_array);
        let keys = keys.ok_or_else(|| Error::Unavailable("Failed to fetch JWKS".into()))?;
        let signing = keys
            .iter()
            .filter_map(Value::as_object)
            .filter(|k| k.get("use").and_then(Value::as_str).is_none_or(|usage| usage == "sig"));
        Ok(signing.filter_map(|k| Some((k.get("kid")?.as_str()?.to_owned(), VerifyingKey::from_jwk(k)?))).collect())
    }

    async fn get_json(&self, url: &str) -> Result<Object> {
        let request = self.http.request(reqwest::Method::GET, url).timeout(Duration::from_secs(10));
        let response = self.http.send(request).await?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(Error::Unavailable(format!("the identity provider answered {status} to {url}")));
        }
        let body = response.json().await;
        body.map_err(|_| Error::Unavailable(format!("the identity provider sent no JSON object from {url}")))
    }

    fn userinfo_url(&self) -> Option<String> {
        let derived = || set(&self.config.issuer).map(|i| format!("{}/oidc/v1/userinfo", i.trim_end_matches('/')));
        set(&self.config.userinfo_url).map(str::to_owned).or_else(derived)
    }

    /// The provider's answer about `token`, kept for a few minutes.
    async fn ask_userinfo(&self, url: &str, token: &str) -> Result<Arc<Object>> {
        let key = jws::sha256(token);
        if let Some(known) = self.userinfo.get(&key) {
            return Ok(known);
        }
        let request = self.http.request(reqwest::Method::GET, url).bearer_auth(token).timeout(USERINFO_TIMEOUT);
        let response = self.http.send(request).await?;
        match response.status().as_u16() {
            200 => {}
            401 | 403 => return Err(rejected("Token rejected by userinfo endpoint")),
            status => return Err(Error::Unavailable(format!("Userinfo endpoint returned unexpected status {status}"))),
        }
        let unreadable = |_| Error::Unavailable("Userinfo endpoint returned no JSON object".into());
        let claims: Arc<Object> = Arc::new(response.json().await.map_err(unreadable)?);
        self.userinfo.insert(key, Arc::clone(&claims), USERINFO_TTL);
        Ok(claims)
    }

    /// Validate a token that is no JWT.
    async fn introspect(&self, token: &str) -> Result<Object> {
        let url = self
            .userinfo_url()
            .ok_or_else(|| rejected("Token is not a JWT and userinfo URL cannot be derived (issuer not set)"))?;
        self.ask_userinfo(&url, token).await.map(Arc::unwrap_or_clone)
    }

    /// `claims` and what userinfo adds to them. This can only add: a failure
    /// or an answer about someone else leaves the token's own claims.
    async fn enriched(&self, token: &str, mut claims: Object) -> Object {
        let Some(url) = self.userinfo_url() else { return claims };
        let extra = match self.ask_userinfo(&url, token).await {
            Ok(extra) => extra,
            Err(error) => {
                tracing::warn!(%error, "userinfo enrichment failed; using the token's claims");
                return claims;
            }
        };
        if extra.get("sub").is_some_and(|sub| Some(sub) != claims.get("sub")) {
            tracing::warn!("userinfo answered about another subject; using the token's claims");
            return claims;
        }
        for (name, value) in extra.iter().filter(|(name, _)| !SIGNED_ONLY.contains(&name.as_str())) {
            claims.entry(name).or_insert_with(|| value.clone());
        }
        claims
    }
}

#[cfg(test)]
#[path = "oidc_tests.rs"]
mod tests;

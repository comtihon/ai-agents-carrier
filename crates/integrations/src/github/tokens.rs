//! Tokens of the GitHub App: the App's own JWT and installation tokens.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::gcp::GcpClient;
use carrier_net::jws::{self, RsaSigner};
use carrier_net::TokenCache;
use chrono::{DateTime, Utc};
use tokio::time::Instant;

use super::api::{Rest, REFRESH_BEFORE};
use crate::shared::http::{ApiError, ApiResult};
use crate::shared::json::text;

/// GitHub permission name → level (`read`, `write`, `admin`).
pub type Permissions = BTreeMap<String, String>;

/// GitHub allows at most ten minutes.
const JWT_LIFETIME: i64 = 540;
const CLOCK_SKEW: i64 = 60;
const PERMISSIONS_TTL: Duration = Duration::from_secs(600);

fn rank(level: &str) -> u8 {
    match level {
        "read" => 1,
        "write" => 2,
        "admin" => 3,
        _ => 0,
    }
}

/// `requested` limited to what was `granted`: a missing permission is dropped,
/// a higher level lowered. Never widens.
pub(super) fn clip(requested: &Permissions, granted: &Permissions) -> Permissions {
    let clip_one = |(name, level): (&String, &String)| {
        let have = granted.get(name)?;
        let level = if rank(level) <= rank(have) { level } else { have };
        Some((name.clone(), level.clone()))
    };
    requested.iter().filter_map(clip_one).collect()
}

/// What signs the App JWT.
pub(super) enum AppKey {
    /// The key never leaves Cloud KMS.
    Kms { version: String, gcp: GcpClient },
    /// A key pasted into the UI or set by the deployment.
    Pem(RsaSigner),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TokenKey {
    installation: u64,
    repositories: Vec<String>,
    permissions: Permissions,
}

type Granted = (Option<Permissions>, Instant);

/// Mints and caches the tokens of one App.
pub(super) struct AppTokens {
    app_id: String,
    key: AppKey,
    rest: Rest,
    tokens: TokenCache<TokenKey>,
    granted: Mutex<HashMap<u64, Granted>>,
}

impl AppTokens {
    pub fn new(app_id: String, key: AppKey, rest: Rest) -> Self {
        Self { app_id, key, rest, tokens: TokenCache::new(REFRESH_BEFORE), granted: Mutex::default() }
    }

    pub fn rest(&self) -> &Rest {
        &self.rest
    }

    /// A JWT that proves carrier is the App.
    pub async fn app_jwt(&self) -> Result<String> {
        let now = Utc::now().timestamp();
        let claims = json!({"iat": now - CLOCK_SKEW, "exp": now + JWT_LIFETIME, "iss": self.app_id});
        match &self.key {
            AppKey::Pem(signer) => signer.sign(Object::from_iter([("typ".into(), "JWT".into())]), &claims),
            AppKey::Kms { version, gcp } => {
                let input = jws::signing_input(&json!({"alg": "RS256", "typ": "JWT"}), &claims);
                let signature = gcp.sign_sha256(version, &jws::sha256(&input)).await?;
                Ok(jws::attach(&input, &signature))
            }
        }
    }

    /// What the installation was granted; `None` when GitHub cannot say, which
    /// is remembered too so it is not asked on every mint.
    pub async fn permissions(&self, installation: u64) -> Option<Permissions> {
        let cached = self.granted.lock().unwrap_or_else(PoisonError::into_inner).get(&installation).cloned();
        if let Some((granted, until)) = cached {
            if Instant::now() < until {
                return granted;
            }
        }
        let granted =
            match self.app_get(&format!("/app/installations/{installation}"), "reading the installation").await {
                Ok(view) => view["permissions"]
                    .as_object()
                    .map(|p| p.iter().map(|(name, level)| (name.clone(), text(level))).collect()),
                Err(error) => {
                    tracing::info!(installation, %error, "GitHub App: installation permissions unavailable");
                    None
                }
            };
        let entry = (granted.clone(), Instant::now() + PERMISSIONS_TTL);
        self.granted.lock().unwrap_or_else(PoisonError::into_inner).insert(installation, entry);
        granted
    }

    /// `GET path` as the App.
    pub async fn app_get(&self, path: &str, what: &str) -> ApiResult<Value> {
        let jwt = self.app_jwt().await?;
        self.rest.call(reqwest::Method::GET, path, &jwt, what, None).await
    }

    async fn effective(&self, installation: u64, permissions: &Permissions) -> Result<Permissions> {
        if permissions.is_empty() {
            return Ok(Permissions::new());
        }
        let Some(granted) = self.permissions(installation).await else { return Ok(permissions.clone()) };
        let clipped = clip(permissions, &granted);
        if clipped.is_empty() {
            let names: Vec<_> = permissions.keys().map(String::as_str).collect();
            return Err(Error::Forbidden(format!(
                "the GitHub App installation has none of the requested permissions ({})",
                names.join(", ")
            )));
        }
        Ok(clipped)
    }

    /// An installation token, narrowed to `repositories` (`owner/name`) and
    /// `permissions` when given. Asking for more than the installation has
    /// still mints, with less.
    pub async fn token(&self, installation: u64, repositories: &[String], permissions: &Permissions) -> Result<String> {
        let permissions = self.effective(installation, permissions).await?;
        let mut repositories = repositories.to_vec();
        repositories.sort_unstable();
        let key = TokenKey { installation, repositories, permissions };
        self.tokens.get(key.clone(), || self.mint(key)).await
    }

    async fn mint(&self, key: TokenKey) -> Result<(String, Duration)> {
        let mut body = Object::new();
        if !key.repositories.is_empty() {
            // Short names within the installation's owner.
            let names: Vec<_> = key.repositories.iter().map(|r| r.rsplit('/').next().unwrap_or(r)).collect();
            body.insert("repositories".into(), json!(names));
        }
        if !key.permissions.is_empty() {
            body.insert("permissions".into(), json!(key.permissions));
        }
        let path = format!("/app/installations/{}/access_tokens", key.installation);
        let jwt = self.app_jwt().await?;
        let failed = |e: ApiError| match e.status {
            Some(status) => {
                ApiError::refused(status, format!("installation token request failed: HTTP {status}")).error
            }
            None => e.error,
        };
        let body = Value::Object(body);
        let answer = self.rest.call(reqwest::Method::POST, &path, &jwt, "minting a token", Some(&body)).await;
        let answer = answer.map_err(failed)?;
        let token = text(&answer["token"]);
        if token.is_empty() {
            return Err(Error::Upstream("installation token request failed: no token in the answer".into()));
        }
        let expires = answer["expires_at"].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok());
        let lifetime = expires.and_then(|t| (t.to_utc() - Utc::now()).to_std().ok());
        tracing::info!(installation = key.installation, "GitHub App: minted an installation token");
        Ok((token, lifetime.unwrap_or(Duration::from_secs(3600))))
    }

    /// Forget a token GitHub refused.
    pub async fn invalidate(&self, installation: u64, repositories: &[String], permissions: &Permissions) {
        let permissions = self.effective(installation, permissions).await.unwrap_or_default();
        let mut repositories = repositories.to_vec();
        repositories.sort_unstable();
        self.tokens.invalidate(&TokenKey { installation, repositories, permissions });
    }
}

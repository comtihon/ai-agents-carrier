//! Tokens of the GitHub App: the App's own JWT and installation tokens.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::gcp::GcpClient;
use carrier_net::jws::{self, RsaSigner};
use carrier_net::TokenCache;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use tokio::time::Instant;

use super::api::{Repo, Rest, REFRESH_BEFORE};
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

/// The `permissions` of GitHub's view of an installation or a token.
pub(super) fn permissions_in(view: &Value) -> Option<Permissions> {
    let named = view["permissions"].as_object()?;
    Some(named.iter().map(|(name, level)| (name.clone(), text(level))).collect())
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

/// Take away what an agent only gets by name; whether there was anything.
fn keep_from_agents(permissions: &mut Permissions) -> bool {
    let actions = permissions.get_mut(ACTIONS).filter(|level| *level == "write");
    let lowered = actions.map(|level| *level = "read".into()).is_some();
    permissions.remove(WORKFLOWS).is_some() || lowered
}

/// What signs the App JWT.
pub(super) enum AppKey {
    /// The key never leaves Cloud KMS.
    Kms { version: String, gcp: GcpClient },
    /// A key pasted into the UI or set by the deployment.
    Pem(RsaSigner),
}

impl AppKey {
    /// The key version, else the private key. Empty strings are unset.
    pub fn of(kms_key_version: &str, private_key: &str, gcp: Option<&GcpClient>) -> Result<Self> {
        if !kms_key_version.is_empty() {
            let gcp = gcp.cloned().ok_or_else(|| {
                Error::Unavailable("the GitHub App key is in Cloud KMS, which this carrier cannot reach".into())
            })?;
            return Ok(Self::Kms { version: kms_key_version.to_owned(), gcp });
        }
        if private_key.is_empty() {
            return Err(Error::Conflict("the GitHub App needs a KMS key version or a private key".into()));
        }
        RsaSigner::from_pem(private_key).map(Self::Pem)
    }
}

/// The permission to change workflow files, which run with the repository's
/// secrets as soon as they are pushed.
pub(super) const WORKFLOWS: &str = "workflows";
/// The permission for GitHub Actions. Who may write there starts deployments and
/// deletes logs.
pub(super) const ACTIONS: &str = "actions";

/// Starts the refusal that names the repositories a token cannot be had for.
pub(crate) const NO_ACCESS: &str = "the GitHub App has no access to";
/// Enough for the list of a step, without a burst of calls for a long one.
const CHECKED_AT_ONCE: usize = 8;

/// What an installation token is for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Scope {
    pub installation: u64,
    /// `owner/name`; empty = all of the installation.
    pub repositories: Vec<String>,
    /// Empty = everything the installation was granted.
    pub permissions: Permissions,
    /// An agent's token has [`WORKFLOWS`] and may write [`ACTIONS`] only if
    /// `permissions` names it.
    for_agent: bool,
}

impl Scope {
    fn new(installation: u64, repositories: &[String], permissions: &Permissions, for_agent: bool) -> Self {
        let mut repositories = repositories.to_vec();
        repositories.sort_unstable();
        Self { installation, repositories, permissions: permissions.clone(), for_agent }
    }

    pub fn everything(installation: u64) -> Self {
        Self::new(installation, &[], &Permissions::new(), false)
    }

    pub fn of_agent(installation: u64, repositories: &[String], permissions: &Permissions) -> Self {
        Self::new(installation, repositories, permissions, true)
    }

    /// For writing to one repository.
    pub fn one(installation: u64, repository: &str, permissions: &Permissions) -> Self {
        Self::new(installation, &[repository.to_owned()], permissions, false)
    }
}

/// Where the App is installed for one repository.
#[derive(Clone)]
pub(super) struct Installed {
    pub installation: u64,
    pub granted: Permissions,
    pub until: Instant,
}

struct Minted {
    token: String,
    lifetime: Duration,
    /// What GitHub says it can do.
    permissions: Permissions,
}

type Granted = (Option<Permissions>, Instant);

/// Mints and caches the tokens of one App.
pub(super) struct AppTokens {
    app_id: String,
    key: AppKey,
    rest: Rest,
    tokens: TokenCache<Scope>,
    granted: Mutex<HashMap<u64, Granted>>,
    /// By repository, for Apps whose installations are not connected.
    pub(super) installed: Mutex<HashMap<String, Installed>>,
}

impl AppTokens {
    pub fn new(app_id: String, key: AppKey, rest: Rest) -> Self {
        let (granted, installed) = Default::default();
        Self { app_id, key, rest, tokens: TokenCache::new(REFRESH_BEFORE), granted, installed }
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
                Ok(view) => permissions_in(&view),
                Err(error) => {
                    tracing::info!(installation, %error, "GitHub App: installation permissions unavailable");
                    None
                }
            };
        self.learn(installation, granted.clone());
        granted
    }

    /// Remember what the installation was granted.
    pub fn learn(&self, installation: u64, granted: Option<Permissions>) {
        let entry = (granted, Instant::now() + PERMISSIONS_TTL);
        self.granted.lock().unwrap_or_else(PoisonError::into_inner).insert(installation, entry);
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

    async fn effective_scope(&self, scope: &Scope) -> Result<Scope> {
        let permissions = self.effective(scope.installation, &scope.permissions).await?;
        Ok(Scope { permissions, ..scope.clone() })
    }

    /// An installation token for `scope`. Asking for more than the
    /// installation has still mints, with less.
    pub async fn token(&self, scope: &Scope) -> Result<String> {
        let scope = self.effective_scope(scope).await?;
        self.tokens.get(scope.clone(), || self.mint(scope)).await
    }

    async fn mint(&self, scope: Scope) -> Result<(String, Duration)> {
        let mut minted = self.mint_once(&scope).await?;
        if scope.for_agent && scope.permissions.is_empty() && keep_from_agents(&mut minted.permissions) {
            if minted.permissions.is_empty() {
                return Err(Error::Forbidden("the GitHub App has no permission an agent may use".into()));
            }
            minted = self.mint_once(&Scope { permissions: minted.permissions, ..scope }).await?;
        }
        Ok((minted.token, minted.lifetime))
    }

    async fn mint_once(&self, key: &Scope) -> Result<Minted> {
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
        let answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                // GitHub refuses all for one it does not know, without a name.
                let missing = if error.is(422) { self.out_of_reach(key, &jwt).await } else { Vec::new() };
                if missing.is_empty() {
                    return Err(failed(error));
                }
                return Err(Error::Forbidden(format!(
                    "{NO_ACCESS} {}: add it to the App's installation, or correct the name or remove it here if it \
                     was renamed or deleted",
                    missing.join(", ")
                )));
            }
        };
        let token = text(&answer["token"]);
        if token.is_empty() {
            return Err(Error::Upstream("installation token request failed: no token in the answer".into()));
        }
        let expires = answer["expires_at"].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok());
        let lifetime = expires.and_then(|t| (t.to_utc() - Utc::now()).to_std().ok());
        tracing::info!(installation = key.installation, "GitHub App: minted an installation token");
        let lifetime = lifetime.unwrap_or(Duration::from_secs(3600));
        Ok(Minted { token, lifetime, permissions: permissions_in(&answer).unwrap_or_default() })
    }

    /// The repositories of `scope` that its installation does not cover, as far
    /// as GitHub says.
    async fn out_of_reach(&self, scope: &Scope, jwt: &str) -> Vec<String> {
        let check = |repo: Repo| async move {
            let path = format!("/repos/{}/installation", repo.as_str());
            let missing = match self.rest.call(reqwest::Method::GET, &path, jwt, "looking for a repository", None).await
            {
                Ok(view) => view["id"].as_u64().is_some_and(|id| id != scope.installation),
                // It moved, so its name is another one now.
                Err(error) => error.is(404) || error.is(301),
            };
            missing.then(|| repo.as_str().to_owned())
        };
        let checks: Vec<_> = scope.repositories.iter().filter_map(|name| Repo::parse(name).ok()).map(check).collect();
        futures::stream::iter(checks).buffered(CHECKED_AT_ONCE).filter_map(std::future::ready).collect().await
    }

    /// Forget a token GitHub refused.
    pub async fn invalidate(&self, scope: &Scope) {
        // One that cannot be minted is not kept either.
        if let Ok(scope) = self.effective_scope(scope).await {
            self.tokens.invalidate(&scope);
        }
    }
}

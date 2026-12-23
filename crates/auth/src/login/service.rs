use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use carrier_core::model::{Permission, TeamRole};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::jws;
use chrono::Utc;
use tokio::sync::OnceCell;
use tokio::time::Instant;

use super::decision::{LoginDecision, TeamDecision, TeamRef};
use super::script::{LoginScript, ScriptEngine};
use super::store::LoginScriptStore;
use crate::directory::{Directory, Team, User};
use crate::policy::AuthorizationPolicy;

/// Where the login script comes from.
#[derive(Debug, Clone)]
pub struct LoginConfig {
    /// Set by the deployment; wins over a stored one, which it disables.
    pub script: Option<String>,
    /// Longest one run may take.
    pub timeout: Duration,
    /// The program to run scripts in, normally `std::env::current_exe()`; its
    /// `main` must call [`super::serve_login_script_worker`]. `None`: in this
    /// process, where a script that uses up the memory or nests too deeply
    /// takes carrier down with it.
    pub worker: Option<PathBuf>,
}

/// For tokens without `exp` (opaque ones).
const DEFAULT_TTL: Duration = Duration::from_secs(300);
const MAX_TTL: Duration = Duration::from_secs(24 * 3600);
/// A failure is tried again soon, so a passing problem heals.
const FAILURE_TTL: Duration = Duration::from_secs(30);
/// How long a script stored through another replica may go unnoticed.
const REFRESH: Duration = Duration::from_secs(3);
/// Longer than any run.
const RUN_TTL: Duration = Duration::from_secs(120);

type Decision = Option<Arc<LoginDecision>>;

struct Stored {
    version: u64,
    script: Option<LoginScript>,
    checked_at: Instant,
}

/// Runs the login script the first time a token is seen and applies what it
/// decides.
///
/// A script that fails neither locks anyone out nor grants anything: the
/// caller is served as if there were none.
pub struct LoginService {
    pub(super) config: LoginConfig,
    pub(super) engine: ScriptEngine,
    configured: Option<LoginScript>,
    pub(super) store: Option<LoginScriptStore>,
    pub(super) directory: Option<Arc<Directory>>,
    pub(super) policy: Arc<AuthorizationPolicy>,
    stored: tokio::sync::Mutex<Option<Stored>>,
    /// By script version and token hash. Concurrent first requests of one
    /// token share the cell and with it a single run.
    decisions: crate::cache::ExpiringMap<(String, Vec<u8>), Arc<OnceCell<Decision>>>,
    /// Bumped by [`Self::invalidate`], part of every key.
    generation: Mutex<u64>,
}

impl LoginService {
    /// Fails when the deployment's own script does not load: it must not
    /// silently start without one.
    pub async fn new(
        config: LoginConfig,
        store: Option<LoginScriptStore>,
        directory: Option<Arc<Directory>>,
        policy: Arc<AuthorizationPolicy>,
    ) -> Result<Self> {
        let engine = ScriptEngine::new(config.timeout, config.worker.clone());
        let configured = match config.script.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(source) => Some(LoginScript::load(source, &engine, "the configured login script").await?),
            None => None,
        };
        Ok(Self {
            config,
            engine,
            configured,
            store,
            directory,
            policy,
            stored: tokio::sync::Mutex::new(None),
            decisions: crate::cache::ExpiringMap::new(10_000),
            generation: Mutex::new(0),
        })
    }

    /// Whether the deployment configured the script itself.
    pub fn is_configured(&self) -> bool {
        self.configured.is_some()
    }

    /// Forget every decision and look at the stored script again.
    pub(super) async fn invalidate(&self) {
        *self.stored.lock().await = None;
        *self.generation.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        self.decisions.clear();
    }

    /// The script to run now and a name for its version.
    async fn active(&self) -> Option<(LoginScript, String)> {
        if let Some(script) = &self.configured {
            return Some((script.clone(), "config".into()));
        }
        let store = self.store.as_ref()?;
        let mut stored = self.stored.lock().await;
        if stored.as_ref().is_none_or(|s| s.checked_at.elapsed() >= REFRESH) {
            match store.get().await {
                Ok(found) => {
                    let version = found.as_ref().map_or(0, |s| s.version);
                    match stored.as_mut().filter(|s| s.version == version) {
                        Some(same) => same.checked_at = Instant::now(),
                        None => {
                            let source = found.and_then(|s| s.script).filter(|s| !s.trim().is_empty());
                            let script = self.compile(source, version).await;
                            *stored = Some(Stored { version, script, checked_at: Instant::now() });
                        }
                    }
                }
                Err(error) => {
                    tracing::error!(%error, "cannot read the stored login script; keeping the last one");
                    if let Some(last) = stored.as_mut() {
                        last.checked_at = Instant::now();
                    }
                }
            }
        }
        let stored = stored.as_ref()?;
        Some((stored.script.clone()?, format!("db:{}", stored.version)))
    }

    async fn compile(&self, source: Option<String>, version: u64) -> Option<LoginScript> {
        match LoginScript::load(&source?, &self.engine, "stored login script").await {
            Ok(script) => Some(script),
            Err(error) => {
                tracing::error!(%error, version, "the stored login script is unusable; running none");
                None
            }
        }
    }

    /// What the script decided for the login with `token`. `None`: no script,
    /// or it failed; the token's own roles count.
    pub async fn decide(&self, token: &str, claims: &Object) -> Decision {
        let (script, version) = self.active().await?;
        let generation = *self.generation.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (format!("{generation}:{version}"), jws::sha256(token));
        let fresh = Arc::new(OnceCell::new());
        let cell = self.decisions.get_or_insert(key.clone(), Arc::clone(&fresh), RUN_TTL).unwrap_or(fresh);
        let run = || async {
            let (decision, ttl) = self.login(&script, claims).await;
            let done = Arc::new(OnceCell::new_with(Some(decision.clone())));
            self.decisions.insert(key, done, ttl);
            decision
        };
        cell.get_or_init(run).await.clone()
    }

    /// One login, and how long its outcome holds.
    async fn login(&self, script: &LoginScript, claims: &Object) -> (Decision, Duration) {
        let sub = claims.get("sub").and_then(Value::as_str).filter(|s| !s.is_empty());
        let (user, teams) = self.context(sub).await;
        let decision = match script.run(&login_context(claims, user.as_ref(), &teams)).await {
            Ok(decision) => decision,
            Err(error) => {
                tracing::error!(user = sub, "login script failed, using the token's roles: {error}");
                return (None, FAILURE_TTL);
            }
        };
        let roles = effective_roles(&self.policy, claims, Some(&decision));
        // Someone who is refused leaves nothing behind.
        let admitted = self.policy.evaluate(&roles).permissions.contains(&Permission::Access);
        let mut ttl = token_ttl(claims);
        if let (true, Some(sub), Some(directory)) = (admitted, sub, &self.directory) {
            if let Err(error) = apply(directory, sub, user.as_ref(), &teams, &decision).await {
                tracing::error!(%error, user = sub, "could not store what the login script decided");
                ttl = FAILURE_TTL;
            }
        }
        (Some(Arc::new(decision)), ttl)
    }

    /// The stored user and all teams, for `ctx`.
    pub(super) async fn context(&self, sub: Option<&str>) -> (Option<User>, BTreeMap<String, Team>) {
        let Some(directory) = &self.directory else { return Default::default() };
        let read = async {
            let user = match sub {
                Some(sub) => directory.user(sub).await?,
                None => None,
            };
            Ok::<_, Error>((user, directory.team_index().await?))
        };
        read.await.unwrap_or_else(|error| {
            tracing::error!(%error, "cannot read the user directory; running the login script without it");
            Default::default()
        })
    }
}

fn token_ttl(claims: &Object) -> Duration {
    let Some(exp) = claims.get("exp").and_then(Value::as_f64) else { return DEFAULT_TTL };
    let left = exp - Utc::now().timestamp() as f64;
    Duration::from_secs_f64(left.clamp(1.0, MAX_TTL.as_secs_f64()))
}

/// The `ctx` argument of `onLogin`.
pub(super) fn login_context(claims: &Object, user: Option<&User>, teams: &BTreeMap<String, Team>) -> Value {
    let stored = user.map(|user| {
        let team =
            user.membership().map(|(id, role)| json!({"id": id, "name": teams.get(id).map(|t| &t.name), "role": role}));
        json!({"sub": user.sub, "name": user.name, "email": user.email, "team": team})
    });
    let teams: Vec<_> = teams.values().map(|t| json!({"id": t.id, "name": t.name})).collect();
    json!({"claims": claims, "user": stored, "teams": teams})
}

/// The script's roles, else the token's. A denied role of the token stays: a
/// script must not turn a customer's token into a staff one.
pub(crate) fn effective_roles(
    policy: &AuthorizationPolicy,
    claims: &Object,
    decision: Option<&LoginDecision>,
) -> BTreeSet<String> {
    let own = policy.roles_of(claims);
    match decision.and_then(|d| d.roles.as_ref()) {
        Some(roles) => roles | &policy.denied(&own),
        None => own,
    }
}

async fn apply(
    directory: &Directory,
    sub: &str,
    user: Option<&User>,
    teams: &BTreeMap<String, Team>,
    decision: &LoginDecision,
) -> Result<()> {
    if decision.name.is_some() || decision.email.is_some() {
        directory.record_profile(sub, decision.name.as_deref(), decision.email.as_deref()).await?;
    }
    let current = user.and_then(User::membership);
    match &decision.team {
        TeamDecision::Keep => {}
        TeamDecision::Clear => {
            if current.is_some() {
                directory.set_membership(sub, None).await?;
                tracing::info!(user = sub, "login script removed the user from their team");
            }
        }
        TeamDecision::Assign(reference, role) => {
            let Some(team) = find_or_create(directory, teams, reference).await? else {
                tracing::error!(user = sub, ?reference, "login script assigned an unknown team; membership unchanged");
                return Ok(());
            };
            let wanted: (&str, TeamRole) = (&team.id, *role);
            if current != Some(wanted) {
                directory.set_membership(sub, Some(wanted)).await?;
                tracing::info!(user = sub, team = %team.name, ?role, "login script set the user's team");
            }
        }
    }
    Ok(())
}

async fn find_or_create(
    directory: &Directory,
    teams: &BTreeMap<String, Team>,
    reference: &TeamRef,
) -> Result<Option<Team>> {
    let name = match reference {
        TeamRef::Id(id) => return directory.team(id).await,
        TeamRef::Name(name) => name,
    };
    if let Some(team) = teams.values().find(|t| t.name == *name) {
        return Ok(Some(team.clone()));
    }
    match directory.create_team(name).await {
        Ok(team) => Ok(Some(team)),
        // Another login created it a moment ago.
        Err(Error::Conflict(_)) => Ok(directory.teams().await?.into_iter().find(|t| t.name == *name)),
        Err(error) => Err(error),
    }
}

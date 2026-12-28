//! How an app gets, shows and changes its credential.
//!
//! It asks to be connected and gets a link for its admin; whoever opens the
//! link in carrier's UI sees the same number the app shows and approves; the
//! app polls and gets its credential once. As with machines, the link only
//! selects the request: the credential goes to whoever holds the poll token,
//! which never leaves the app. Where the app cannot show a link, somebody
//! makes a connection key in carrier and pastes it there.

use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use carrier_agents::runners::{hash, matches, random_secret, RateLimit};
use carrier_core::model::Caller;
use carrier_core::ports::{KeyValueStore, Repository};
use carrier_core::{json, Error, Result, Value};
use chrono::{DateTime, TimeDelta, Utc};
use uuid::Uuid;

use super::model::{About, ConnectRequest, ConnectedApp, Decision};
use super::provision;
use crate::app::Services;
use crate::http::Evidence;

const REQUESTS: &str = "app_connect_requests";
const DECISIONS: &str = "app_connect_decisions";
const WAITS: Duration = Duration::from_secs(600);
const KEY_LIVES: TimeDelta = TimeDelta::hours(1);
const MAX_RACES: u32 = 20;

/// An app that has shown its credential.
pub struct AuthenticatedApp(ConnectedApp);

impl Deref for AuthenticatedApp {
    type Target = ConnectedApp;
    fn deref(&self) -> &ConnectedApp {
        &self.0
    }
}

impl Evidence for AuthenticatedApp {}

/// Handed out once.
pub struct Credential {
    pub app: ConnectedApp,
    pub token: String,
}

impl Evidence for Credential {}

/// Given only to whoever has the poll token.
pub enum Poll {
    Pending,
    Denied,
    Approved(Box<Credential>),
}

impl Evidence for Poll {}

pub struct NewRequest {
    pub id: String,
    pub code: String,
    pub poll_token: String,
    pub expires_at: DateTime<Utc>,
}

pub struct Apps {
    pub stored: Arc<dyn Repository<ConnectedApp>>,
    pub values: Arc<dyn KeyValueStore>,
    pub asked: RateLimit,
}

fn clip(text: &str, max: usize) -> String {
    text.trim().chars().filter(|c| !c.is_control()).take(max).collect()
}

/// What an app says about itself is shown to whoever approves it.
fn checked(about: About) -> Result<About> {
    let kind = provision::kind(&about.kind)?;
    let url = clip(&about.url, 300);
    let is_web = url::Url::parse(&url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
    if !url.is_empty() && !is_web {
        return Err(Error::BadRequest("url must be an http or https address".into()));
    }
    let name = Some(clip(&about.name, 80)).filter(|name| !name.is_empty()).unwrap_or_else(|| kind.name.clone());
    Ok(About { kind: kind.kind.clone(), name, url, version: clip(&about.version, 40) })
}

fn unknown_request() -> Error {
    Error::NotFound("No app is waiting to be connected with this link (it may have expired)".into())
}

fn new_app(about: About, caller: &Caller) -> ConnectedApp {
    let id = Uuid::new_v4().simple().to_string();
    let subject = caller.subject();
    ConnectedApp {
        id: format!("{}-{}", about.kind, clip(&id, 10)),
        kind: about.kind,
        name: about.name,
        url: about.url,
        version: about.version,
        workflows: Vec::new(),
        agents: Vec::new(),
        made_workflows: Vec::new(),
        made_agents: Vec::new(),
        secret_hash: String::new(),
        previous_secret_hash: None,
        key_hash: None,
        key_expires_at: None,
        owner_id: subject.map(|s| s.id.clone()),
        owner_name: subject.and_then(|s| s.name.clone().or_else(|| s.email.clone())),
        created_at: Utc::now(),
        last_seen: None,
    }
}

impl Apps {
    /// Apply `change` to the app as it is stored; `None` when it is gone or
    /// `change` refuses.
    async fn edit(
        &self,
        id: &str,
        change: impl Fn(&mut ConnectedApp) -> bool + Send + Sync,
    ) -> Result<Option<ConnectedApp>> {
        for _ in 0..MAX_RACES {
            let Some(mut found) = self.stored.get_versioned(id).await? else { return Ok(None) };
            if !change(&mut found.item) {
                return Ok(None);
            }
            if self.stored.replace_version(&found.item, &found.version).await? {
                return Ok(Some(found.item));
            }
        }
        Err(Error::Conflict(format!("App '{id}' is changed by too many others, try again")))
    }

    // ── connecting ──────────────────────────────────────────────────────

    pub async fn ask(&self, about: About, ip: Option<String>) -> Result<NewRequest> {
        if !self.asked.take(ip.as_deref().unwrap_or("?")) {
            return Err(Error::Exhausted("too many requests from this address; try again later".into()));
        }
        let about = checked(about)?;
        let (id, poll_token) = (Uuid::new_v4().simple().to_string(), random_secret()?);
        let code = format!("{:06}", Uuid::new_v4().as_u128() % 1_000_000);
        let now = Utc::now();
        let expires_at = now + WAITS;
        let request = ConnectRequest {
            code_hash: hash(&code),
            poll_hash: hash(&poll_token),
            about,
            ip,
            created_at: now,
            expires_at,
            decision: None,
        };
        self.values.set(REQUESTS, &id, json!(request), Some(WAITS)).await?;
        Ok(NewRequest { id, code, poll_token, expires_at })
    }

    async fn request(&self, id: &str) -> Result<Option<ConnectRequest>> {
        let stored = self.values.get(REQUESTS, id).await?;
        let request = stored.map(serde_json::from_value::<ConnectRequest>).transpose().map_err(Error::internal)?;
        Ok(request.filter(|request| request.expires_at > Utc::now()))
    }

    /// The request a link names, while nobody decided on it.
    pub async fn waiting(&self, id: &str, code: &str) -> Result<ConnectRequest> {
        let request = self.request(id).await?.filter(|r| r.decision.is_none() && matches(&r.code_hash, code));
        request.ok_or_else(unknown_request)
    }

    async fn decide(&self, id: &str, mut request: ConnectRequest, decision: Decision) -> Result<()> {
        request.decision = Some(decision);
        self.values.set(REQUESTS, id, json!(request), Some(WAITS)).await
    }

    /// Only one decision counts, and one that could not be carried out is
    /// none.
    async fn reserve(&self, id: &str) -> Result<()> {
        if self.values.set_once(DECISIONS, id, Value::Bool(true), Some(WAITS)).await? {
            return Ok(());
        }
        Err(Error::Conflict("this request was already decided".into()))
    }

    pub async fn approve(
        &self,
        services: &Arc<Services>,
        caller: &Caller,
        id: &str,
        code: &str,
        agents: &[String],
    ) -> Result<ConnectedApp> {
        let request = self.waiting(id, code).await?;
        self.reserve(id).await?;
        let created = self.create(services, caller, request.about.clone(), agents, None).await;
        let app = match created {
            Ok(app) => app,
            Err(error) => {
                self.values.delete(DECISIONS, id).await?;
                return Err(error);
            }
        };
        self.decide(id, request, Decision::Approved(app.id.clone())).await?;
        tracing::info!(app = app.id, "app approved");
        Ok(app)
    }

    pub async fn deny(&self, id: &str, code: &str) -> Result<()> {
        let request = self.waiting(id, code).await?;
        self.reserve(id).await?;
        self.decide(id, request, Decision::Denied).await
    }

    pub async fn poll(&self, id: &str, poll_token: Option<&str>) -> Result<Poll> {
        let request = self.request(id).await?;
        let known = request.zip(poll_token).filter(|(request, token)| matches(&request.poll_hash, token));
        let (request, _) = known.ok_or_else(unknown_request)?;
        match request.decision {
            None => Ok(Poll::Pending),
            Some(Decision::Denied) => Ok(Poll::Denied),
            Some(Decision::Approved(app)) => {
                // Whoever takes the request away gets the credential.
                if self.values.take(REQUESTS, id).await?.is_none() {
                    return Err(unknown_request());
                }
                let secret = random_secret()?;
                let given = self.edit(&app, |app| {
                    app.secret_hash = hash(&secret);
                    app.last_seen = Some(Utc::now());
                    true
                });
                let app = given.await?.ok_or_else(unknown_request)?;
                Ok(Poll::Approved(Box::new(Credential { token: format!("{}.{secret}", app.id), app })))
            }
        }
    }

    async fn create(
        &self,
        services: &Arc<Services>,
        caller: &Caller,
        about: About,
        agents: &[String],
        key: Option<&str>,
    ) -> Result<ConnectedApp> {
        let kind = provision::kind(&about.kind)?;
        let mut app = new_app(about, caller);
        app.key_hash = key.map(hash);
        app.key_expires_at = key.map(|_| Utc::now() + KEY_LIVES);
        kind.provision(services, caller, &mut app, agents).await?;
        if let Err(error) = self.stored.insert(&app).await {
            provision::remove(services, &app).await;
            return Err(error);
        }
        Ok(app)
    }

    /// An app that is not there yet, and what it proves itself with once.
    pub async fn create_key(
        &self,
        services: &Arc<Services>,
        caller: &Caller,
        about: About,
        agents: &[String],
    ) -> Result<(ConnectedApp, String)> {
        let secret = random_secret()?;
        let app = self.create(services, caller, checked(about)?, agents, Some(&secret)).await?;
        let key = format!("{}.{secret}", app.id);
        Ok((app, key))
    }

    /// Exchange a connection key for a credential.
    pub async fn redeem(&self, key: &str, about: About, ip: Option<&str>) -> Result<Credential> {
        if !self.asked.take(ip.unwrap_or("?")) {
            return Err(Error::Exhausted("too many requests from this address; try again later".into()));
        }
        let about = checked(about)?;
        let refused = || Error::Unauthorized("This connection key is wrong, expired or was used already".into());
        let (id, key) = key.split_once('.').ok_or_else(refused)?;
        let secret = random_secret()?;
        let given = self.edit(id, |app| {
            let expired = app.key_expires_at.is_none_or(|at| at <= Utc::now());
            let fits = app.key_hash.as_ref().is_some_and(|hashed| matches(hashed, key));
            if expired || !fits || app.kind != about.kind {
                return false;
            }
            (app.key_hash, app.key_expires_at) = (None, None);
            app.secret_hash = hash(&secret);
            app.name.clone_from(&about.name);
            app.url.clone_from(&about.url);
            app.version.clone_from(&about.version);
            app.last_seen = Some(Utc::now());
            true
        });
        let app = given.await?.ok_or_else(refused)?;
        Ok(Credential { token: format!("{}.{secret}", app.id), app })
    }

    // ── being connected ─────────────────────────────────────────────────

    pub async fn authenticate(&self, token: Option<&str>) -> Result<AuthenticatedApp> {
        let refused = || Error::Unauthorized("Unknown or disconnected app".into());
        let (id, secret) = token.and_then(|token| token.split_once('.')).ok_or_else(refused)?;
        let app = self.stored.get(id).await?.ok_or_else(refused)?;
        let current = matches(&app.secret_hash, secret);
        if !current && !app.previous_secret_hash.as_ref().is_some_and(|hashed| matches(hashed, secret)) {
            return Err(refused());
        }
        let (now, retires) = (Utc::now(), current && app.previous_secret_hash.is_some());
        if !retires && app.last_seen.is_some_and(|at| now - at < TimeDelta::minutes(1)) {
            return Ok(AuthenticatedApp(app));
        }
        let seen = self.edit(id, |app| {
            app.last_seen = Some(now);
            if retires && matches(&app.secret_hash, secret) {
                app.previous_secret_hash = None;
            }
            true
        });
        seen.await?.map(AuthenticatedApp).ok_or_else(refused)
    }

    /// A new credential; the one in use works until the new one was used.
    pub async fn rotate(&self, app: &AuthenticatedApp) -> Result<Credential> {
        let secret = random_secret()?;
        let changed = self.edit(&app.id, |app| {
            app.previous_secret_hash = Some(std::mem::replace(&mut app.secret_hash, hash(&secret)));
            true
        });
        let app = changed.await?.ok_or_else(|| Error::NotFound("the app was disconnected".into()))?;
        Ok(Credential { token: format!("{}.{secret}", app.id), app })
    }

    // ── managing ────────────────────────────────────────────────────────

    pub async fn list(&self, caller: &Caller) -> Result<Vec<ConnectedApp>> {
        let mut apps = self.stored.list().await?;
        apps.retain(|app| app.is_managed_by(caller));
        Ok(apps)
    }

    pub async fn get(&self, caller: &Caller, id: &str) -> Result<ConnectedApp> {
        let app = self.stored.get(id).await?.filter(|app| app.is_managed_by(caller));
        app.ok_or_else(|| Error::NotFound(format!("App '{id}' not found")))
    }

    /// Set what the app may use. `None` leaves a list as it is.
    pub async fn allow(
        &self,
        services: &Arc<Services>,
        caller: &Caller,
        id: &str,
        workflows: Option<Vec<String>>,
        agents: Option<Vec<String>>,
    ) -> Result<ConnectedApp> {
        let app = self.get(caller, id).await?;
        // Only what the caller could use themself; what it has already stays.
        for workflow in workflows.iter().flatten().filter(|id| !app.workflows.contains(id)) {
            services.workflows.get(caller, workflow).await?;
        }
        for agent in agents.iter().flatten().filter(|id| !app.agents.contains(id)) {
            services.agents.get(caller, agent).await?;
        }
        let changed = self.edit(id, |app| {
            if let Some(workflows) = &workflows {
                app.workflows.clone_from(workflows);
            }
            if let Some(agents) = &agents {
                app.agents.clone_from(agents);
            }
            true
        });
        changed.await?.ok_or_else(|| Error::NotFound(format!("App '{id}' not found")))
    }

    pub async fn disconnect(&self, services: &Arc<Services>, app: &ConnectedApp) -> Result<()> {
        // First, so that it can start nothing more.
        self.stored.delete(&app.id).await?;
        provision::remove(services, app).await;
        tracing::info!(app = app.id, "app disconnected");
        Ok(())
    }
}

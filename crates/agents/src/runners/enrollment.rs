//! Connecting a machine by number matching.
//!
//! The machine shows its user a 6-digit number; a signed-in user types it into
//! carrier's UI and approves; the machine polls and gets its credential once.
//! The number only selects the request: the credential goes to whoever holds
//! the poll token, which never leaves the machine. Both are stored hashed.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use carrier_core::model::{Caller, Ownership};
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, TimeDelta, Utc};
use ring::rand::SecureRandom;
use serde::Serialize;
use tokio::time::Instant;
use uuid::Uuid;

use super::{agent_names, default_agent, hash, matches, random_secret, reported, AuthenticatedRunner};
use crate::model::{edit, EnrollmentStatus, Runner, RunnerEnrollment};
use crate::ports::{DeviceKeys, KnownMachines, SignedRequest};
use crate::text::clip;

const WINDOW: Duration = Duration::from_secs(600);
const WRONG_NUMBER: &str = "no machine is waiting with that number (it may have expired)";

/// At most `limit` events per key within ten minutes, in this process.
pub struct RateLimit {
    limit: usize,
    events: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl RateLimit {
    pub fn new(limit: usize) -> Self {
        Self { limit, events: Mutex::default() }
    }

    /// Count an event, unless the limit is reached. Counting first and taking
    /// it back is what stops many attempts made at the same time.
    pub fn take(&self, key: &str) -> bool {
        let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        events.retain(|_, times| {
            times.retain(|t| t.elapsed() < WINDOW);
            !times.is_empty()
        });
        let times = events.entry(key.into()).or_default();
        let free = times.len() < self.limit;
        if free {
            times.push_back(Instant::now());
        }
        free
    }

    /// It was no such event after all.
    fn give_back(&self, key: &str) {
        let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(times) = events.get_mut(key) {
            times.pop_back();
        }
    }
}

/// A request to connect a machine, as answered to the machine. Holds secrets.
#[derive(Clone, Serialize)]
pub struct NewEnrollment {
    pub enrollment_id: String,
    pub poll_token: String,
    pub code: String,
    pub expires_at: DateTime<Utc>,
    pub interval_s: u32,
}

impl fmt::Debug for NewEnrollment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewEnrollment").field("enrollment_id", &self.enrollment_id).finish_non_exhaustive()
    }
}

/// What a waiting machine is told.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Poll {
    Pending,
    Denied,
    Expired,
    /// The credential was handed out before. Answered with HTTP 410.
    Consumed,
    Approved {
        runner_id: String,
        runner_name: String,
        token: String,
    },
}

impl fmt::Debug for Poll {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pending => f.write_str("Pending"),
            Self::Denied => f.write_str("Denied"),
            Self::Expired => f.write_str("Expired"),
            Self::Consumed => f.write_str("Consumed"),
            Self::Approved { runner_id, .. } => {
                f.debug_struct("Approved").field("runner_id", runner_id).finish_non_exhaustive()
            }
        }
    }
}

/// A user's decision to connect a machine.
#[derive(Debug, Clone, Default)]
pub struct Approval {
    pub name: Option<String>,
    pub ownership: Ownership,
}

/// See the module documentation.
pub struct Enrollments {
    requests: Arc<dyn Repository<RunnerEnrollment>>,
    runners: Arc<dyn Repository<Runner>>,
    keys: Arc<dyn DeviceKeys>,
    known: Option<Arc<dyn KnownMachines>>,
    ttl: Duration,
    creates: RateLimit,
    wrong_codes: RateLimit,
}

/// The number as typed, without spaces and dashes.
fn digits(code: &str) -> Option<String> {
    let digits: String = code.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
    (digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_digit())).then_some(digits)
}

fn random_code() -> Result<String> {
    // The bias of a 64-bit remainder by a million is negligible.
    let mut bytes = [0u8; 8];
    ring::rand::SystemRandom::new().fill(&mut bytes).map_err(|_| Error::internal("no randomness available"))?;
    Ok(format!("{:06}", u64::from_le_bytes(bytes) % 1_000_000))
}

impl Enrollments {
    /// `known`: machines approved by a definition repository.
    pub fn new(
        requests: Arc<dyn Repository<RunnerEnrollment>>,
        runners: Arc<dyn Repository<Runner>>,
        keys: Arc<dyn DeviceKeys>,
        known: Option<Arc<dyn KnownMachines>>,
        ttl: Duration,
    ) -> Self {
        Self { requests, runners, keys, known, ttl, creates: RateLimit::new(10), wrong_codes: RateLimit::new(5) }
    }

    async fn with_code(&self, code: &str) -> Result<Option<RunnerEnrollment>> {
        let filter = Object::from_iter([
            ("code_hash".to_owned(), json!(hash(code))),
            ("status".to_owned(), json!(EnrollmentStatus::Pending)),
        ]);
        Ok(self.requests.find(filter).await?.into_iter().find(|e| e.expires_at > Utc::now()))
    }

    async fn free_code(&self) -> Result<String> {
        for _ in 0..20 {
            let code = random_code()?;
            if self.with_code(&code).await?.is_none() {
                return Ok(code);
            }
        }
        Err(Error::Unavailable("no free approval number; try again".into()))
    }

    /// A machine asks to be connected. `body`: what it reports about itself.
    pub async fn create(&self, body: &Value, ip: Option<&str>) -> Result<NewEnrollment> {
        let address = ip.unwrap_or("?");
        if !self.creates.take(address) {
            let why = "too many enrollment requests from this address; try again later";
            return Err(Error::Exhausted(why.into()));
        }
        if !body.is_object() {
            return Err(Error::BadRequest("JSON object required".into()));
        }
        let now = Utc::now();
        for old in self.requests.list().await? {
            if old.expires_at < now - TimeDelta::days(1) {
                self.requests.delete(&old.id).await?;
            }
        }
        let device_key = match &body["device_key"] {
            Value::Null => None,
            Value::Object(jwk) => {
                let key = self.keys.parse(jwk).map_err(|e| Error::BadRequest(format!("invalid device_key: {e}")))?;
                Some(key.jwk)
            }
            _ => return Err(Error::BadRequest("invalid device_key: must be a JWK object".into())),
        };
        let (code, poll_token) = (self.free_code().await?, random_secret()?);
        let agents = agent_names(&body["agents"]);
        let text = |key: &str, max| reported(&body[key], max).unwrap_or_default();
        let request = RunnerEnrollment {
            id: Uuid::new_v4().simple().to_string(),
            code_hash: hash(&code),
            poll_token_hash: hash(&poll_token),
            status: EnrollmentStatus::Pending,
            hostname: text("hostname", 128),
            os: text("os", 32),
            arch: text("arch", 32),
            tz: reported(&body["tz"], 64),
            version: text("version", 32),
            default_agent: default_agent(&body["default_agent"], &agents),
            agents,
            request_ip: ip.map(str::to_owned),
            device_key,
            created_at: now,
            expires_at: now + self.ttl,
            runner_id: None,
            decided_by: None,
            decided_by_name: None,
        };
        self.requests.insert(&request).await?;
        Ok(NewEnrollment { enrollment_id: request.id, poll_token, code, expires_at: request.expires_at, interval_s: 3 })
    }

    /// What `find` finds, unless `user` tried too many wrong numbers.
    async fn guarded(
        &self,
        user: &str,
        find: impl Future<Output = Result<Option<RunnerEnrollment>>> + Send,
    ) -> Result<RunnerEnrollment> {
        if !self.wrong_codes.take(user) {
            return Err(Error::Exhausted("too many wrong numbers; wait a few minutes and try again".into()));
        }
        let found = find.await;
        if !matches!(found, Ok(None)) {
            self.wrong_codes.give_back(user);
        }
        found?.ok_or_else(|| Error::NotFound(WRONG_NUMBER.into()))
    }

    /// The machine waiting with this number. `user` names who asks, for the
    /// limit on wrong numbers.
    pub async fn lookup(&self, code: &str, user: &str) -> Result<RunnerEnrollment> {
        let find = async {
            match digits(code) {
                Some(code) => self.with_code(&code).await,
                None => Ok(None),
            }
        };
        self.guarded(user, find).await
    }

    async fn pending(&self, id: &str, code: &str, user: &str) -> Result<RunnerEnrollment> {
        let find = async {
            Ok(self.requests.get(id).await?.filter(|e| {
                e.status == EnrollmentStatus::Pending
                    && e.expires_at > Utc::now()
                    && digits(code).is_some_and(|code| matches(&e.code_hash, &code))
            }))
        };
        self.guarded(user, find).await
    }

    /// Decide `request` unless somebody did already.
    async fn decide(
        &self,
        mut request: RunnerEnrollment,
        from: EnrollmentStatus,
        to: EnrollmentStatus,
    ) -> Result<bool> {
        request.status = to;
        self.requests.replace_if(&request, "status", &json!(from)).await
    }

    async fn connect(&self, mut request: RunnerEnrollment, runner: Runner) -> Result<Option<Runner>> {
        let runner = Runner {
            hostname: request.hostname.clone(),
            os: request.os.clone(),
            arch: request.arch.clone(),
            tz: request.tz.clone(),
            version: request.version.clone(),
            agents: request.agents.clone(),
            default_agent: request.default_agent.clone(),
            device_key: request.device_key.clone(),
            proxy_auto_update: true,
            created_at: Some(Utc::now()),
            ..runner
        };
        request.runner_id = Some(runner.id.clone());
        request.decided_by.clone_from(&runner.approved_by);
        request.decided_by_name.clone_from(&runner.approved_by_name);
        if !self.decide(request, EnrollmentStatus::Pending, EnrollmentStatus::Approved).await? {
            return Ok(None);
        }
        self.runners.put(&runner).await?;
        Ok(Some(runner))
    }

    fn thumbprint(&self, request: &RunnerEnrollment) -> Result<Option<String>> {
        let Some(jwk) = &request.device_key else { return Ok(None) };
        let jwk = jwk.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        Ok(Some(self.keys.parse(&jwk)?.thumbprint))
    }

    /// Connect the machine; the caller becomes responsible for it.
    pub async fn approve(
        &self,
        id: &str,
        code: &str,
        user: &str,
        caller: &Caller,
        approval: Approval,
    ) -> Result<Runner> {
        let request = self.pending(id, code, user).await?;
        let subject = caller.subject();
        let given = approval.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
        let name = given.or(Some(request.hostname.trim()).filter(|n| !n.is_empty())).unwrap_or("runner");
        let runner = Runner {
            id: format!("rnr-{}", clip(&Uuid::new_v4().simple().to_string(), 10)),
            name: clip(name, 80).to_owned(),
            ownership: approval.ownership,
            approved_by: subject.map(|s| s.id.clone()),
            approved_by_name: subject.and_then(|s| s.name.clone().or_else(|| s.email.clone())),
            device_key_thumbprint: self.thumbprint(&request)?,
            ..Runner::default()
        };
        self.connect(request, runner).await?.ok_or_else(|| Error::Conflict("this request was already decided".into()))
    }

    pub async fn deny(&self, id: &str, code: &str, user: &str, caller: &Caller) -> Result<()> {
        let mut request = self.pending(id, code, user).await?;
        request.decided_by = caller.subject().map(|s| s.id.clone());
        self.decide(request, EnrollmentStatus::Pending, EnrollmentStatus::Denied).await.map(drop)
    }

    /// Connect a machine a definition repository lists. It must sign this poll
    /// with the listed key: the public key alone gets nothing. Whatever is
    /// missing, the request just keeps waiting for a person.
    async fn approve_known(&self, request: &RunnerEnrollment, signed: &SignedRequest<'_>) -> Result<bool> {
        let (Some(known), Some(thumbprint)) = (&self.known, self.thumbprint(request)?) else { return Ok(false) };
        let Some(listed) = known.find(&thumbprint).await? else { return Ok(false) };
        if let Err(error) = self.keys.verify(signed, &thumbprint).await {
            tracing::warn!(enrollment = request.id, %error, "the device key is listed by a repository but the proof failed");
            return Ok(false);
        }
        let runner = Runner { device_key_thumbprint: Some(thumbprint), ..listed };
        let connected = self.connect(request.clone(), runner).await?;
        if let Some(runner) = &connected {
            tracing::info!(runner = runner.id, name = runner.name, "runner approved by a definition repository");
        }
        Ok(connected.is_some())
    }

    /// A machine asks whether it was approved. `proof` is its signature of
    /// this request at `url`, if it sent one.
    pub async fn poll(&self, id: &str, poll_token: Option<&str>, proof: Option<&str>, url: &str) -> Result<Poll> {
        let find = || async {
            let request = self.requests.get(id).await?;
            let known = request.zip(poll_token).filter(|(e, token)| matches(&e.poll_token_hash, token));
            known.ok_or_else(|| Error::NotFound("unknown enrollment".into()))
        };
        let (mut request, token) = find().await?;
        if let Some(proof) =
            proof.filter(|_| request.status == EnrollmentStatus::Pending && request.expires_at > Utc::now())
        {
            if self.approve_known(&request, &SignedRequest { proof, token, method: "GET", url }).await? {
                request = find().await?.0;
            }
        }
        match request.status {
            EnrollmentStatus::Consumed => Ok(Poll::Consumed),
            EnrollmentStatus::Denied => Ok(Poll::Denied),
            EnrollmentStatus::Pending if request.expires_at <= Utc::now() => Ok(Poll::Expired),
            EnrollmentStatus::Pending => Ok(Poll::Pending),
            EnrollmentStatus::Approved => {
                let runner_id = request.runner_id.clone().unwrap_or_default();
                if self.runners.get(&runner_id).await?.is_none() {
                    // The approval is still being written, or was cut off. The
                    // credential must not be used up for nothing.
                    let waits = request.expires_at > Utc::now();
                    return Ok(if waits { Poll::Pending } else { Poll::Denied });
                }
                if !self.decide(request, EnrollmentStatus::Approved, EnrollmentStatus::Consumed).await? {
                    return Ok(Poll::Consumed);
                }
                let secret = random_secret()?;
                let change = |runner: &mut Runner| {
                    runner.secret_hash = hash(&secret);
                    true
                };
                Ok(match edit(&*self.runners, &runner_id, change).await? {
                    Some(runner) => Poll::Approved {
                        token: format!("{}.{secret}", runner.id),
                        runner_id: runner.id,
                        runner_name: runner.name,
                    },
                    None => Poll::Denied,
                })
            }
        }
    }

    /// Register or replace a machine's device key; its thumbprint. The first
    /// key needs only the runner credential. Another one also needs a proof by
    /// the current key, so a leaked credential cannot take over its grants.
    pub async fn set_device_key(
        &self,
        runner: &AuthenticatedRunner,
        jwk: &Value,
        token: &str,
        proof: Option<&str>,
        url: &str,
    ) -> Result<String> {
        let empty = Object::new();
        let key = self.keys.parse(jwk.as_object().unwrap_or(&empty)).map_err(|e| Error::BadRequest(e.to_string()))?;
        if let Some(current) = &runner.device_key_thumbprint {
            let forbidden = |why: String| Error::Forbidden(why);
            let proof = proof.ok_or_else(|| {
                forbidden("replacing the device key needs a proof signed with the current key".into())
            })?;
            let signed = SignedRequest { proof, token, method: "PUT", url };
            self.keys.verify(&signed, current).await.map_err(|e| forbidden(e.to_string()))?;
        }
        let change = |stored: &mut Runner| {
            // Somebody else registered a key since the check.
            let same = stored.device_key_thumbprint == runner.device_key_thumbprint;
            if same {
                stored.device_key = Some(key.jwk.clone());
                stored.device_key_thumbprint = Some(key.thumbprint.clone());
            }
            same
        };
        match edit(&*self.runners, &runner.id, change).await? {
            Some(stored) if stored.device_key_thumbprint.as_ref() == Some(&key.thumbprint) => Ok(key.thumbprint),
            _ => Err(Error::Conflict("the device key was changed meanwhile; try again".into())),
        }
    }
}

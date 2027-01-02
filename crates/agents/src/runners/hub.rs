//! The live sockets of connected machines.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use carrier_core::ports::{LeaseStore, Repository};
use carrier_core::{json, Error, Result, Value};
use chrono::{DateTime, TimeDelta, Utc};
use futures::StreamExt;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{is_agent_name, RunnerDial};
use crate::acp::{BoxSocket, DialError, Opened, Resumption};
use crate::limits::meters::QuotaMeter;
use crate::model::{edit, AgentLimit, Runner};

/// The machine connects again, and so reaches whoever serves it now.
pub(super) const CLOSE_SUPERSEDED: u16 = 4000;
/// The machine gives up.
pub(super) const CLOSE_REVOKED: u16 = 4403;
pub(super) const PRESENCE_TTL: Duration = Duration::from_secs(90);

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DATA_SOCKET_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a limit without a reset time is believed.
const UNKNOWN_RESET: TimeDelta = TimeDelta::minutes(30);

/// Why a machine did not do what it was asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CallError {
    #[error("machine is offline")]
    Offline,
    #[error("machine did not answer")]
    TimedOut,
    #[error("{0}")]
    Refused(String),
}

type Answers = Mutex<HashMap<String, oneshot::Sender<Result<Value, CallError>>>>;

/// Messages that may wait to be sent to one machine.
const MAX_QUEUED: usize = 256;

/// One machine's control socket.
pub(super) struct Session {
    pub(super) runner_id: String,
    outgoing: mpsc::Sender<Value>,
    /// The code to close the socket with. Apart from the messages, so that a
    /// machine which reads none of them is closed all the same.
    closing: watch::Sender<Option<u16>>,
    waiting: Answers,
    next: AtomicU64,
    registered: AtomicBool,
    /// The restart that led to this socket was counted.
    counted: AtomicBool,
    /// The socket is no longer served.
    pub(super) gone: CancellationToken,
}

/// What the socket of a [`Session`] has to do.
pub(super) struct Orders {
    pub(super) messages: mpsc::Receiver<Value>,
    pub(super) closing: watch::Receiver<Option<u16>>,
}

/// The code to close a socket with, once there is one.
pub(super) async fn told_to_close(closing: &mut watch::Receiver<Option<u16>>) -> u16 {
    match closing.wait_for(Option::is_some).await.map(|code| *code) {
        Ok(Some(code)) => code,
        _ => std::future::pending().await,
    }
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Forgets a request nobody waits for any more.
struct Waiting<'a> {
    answers: &'a Answers,
    id: String,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        lock(self.answers).remove(&self.id);
    }
}

impl Session {
    pub(super) fn new(runner_id: &str) -> (Arc<Self>, Orders) {
        let (outgoing, messages) = mpsc::channel(MAX_QUEUED);
        let (closing, closed) = watch::channel(None);
        let session = Self {
            runner_id: runner_id.into(),
            outgoing,
            closing,
            waiting: Answers::default(),
            next: AtomicU64::new(1),
            registered: AtomicBool::new(false),
            counted: AtomicBool::new(false),
            gone: CancellationToken::new(),
        };
        (Arc::new(session), Orders { messages, closing: closed })
    }

    pub(super) fn send(&self, message: Value) -> Result<(), CallError> {
        self.outgoing.try_send(message).map_err(|error| {
            if matches!(error, mpsc::error::TrySendError::Full(_)) {
                tracing::warn!(runner = self.runner_id, "a machine does not read its messages, closing its socket");
                self.close(CLOSE_SUPERSEDED);
            }
            CallError::Offline
        })
    }

    fn close(&self, code: u16) {
        self.closing.send_if_modified(|closing| {
            let first = closing.is_none();
            closing.get_or_insert(code);
            first
        });
    }

    /// True once: what a machine is told when it connects is not repeated each
    /// time it says something about itself.
    pub(super) fn is_first_registration(&self) -> bool {
        !self.registered.swap(true, Ordering::Relaxed)
    }

    pub(super) async fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, CallError> {
        let id = format!("c{}", self.next.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        lock(&self.waiting).insert(id.clone(), tx);
        let waiting = Waiting { answers: &self.waiting, id };
        self.send(json!({ "jsonrpc": "2.0", "id": waiting.id, "method": method, "params": params }))?;
        tokio::time::timeout(timeout, rx)
            .await
            .map_or(Err(CallError::TimedOut), |answer| answer.unwrap_or(Err(CallError::Offline)))
    }

    pub(super) async fn request(&self, method: &str, params: Value) -> Result<Value, CallError> {
        self.call(method, params, REQUEST_TIMEOUT).await
    }

    pub(super) fn answered(&self, message: &Value) {
        let Some(reply) = message["id"].as_str().and_then(|id| lock(&self.waiting).remove(id)) else { return };
        let error = &message["error"];
        let _ = reply.send(if error.is_null() {
            Ok(message["result"].clone())
        } else {
            Err(CallError::Refused(error["message"].as_str().unwrap_or("error").to_owned()))
        });
    }

    pub(super) fn ended(&self) {
        lock(&self.waiting).clear();
    }

    #[cfg(test)]
    pub(super) fn waiting(&self) -> usize {
        lock(&self.waiting).len()
    }
}

/// A data socket a machine was asked to open: which runner, which connection.
type Expected = (String, String);

/// Forgets a data socket nobody waits for any more; one asked for anew under
/// the same name stays.
struct Expecting<'a> {
    hub: &'a RunnerHub,
    slot: Expected,
    number: u64,
}

impl Drop for Expecting<'_> {
    fn drop(&mut self) {
        let mut awaited = lock(&self.hub.awaited);
        if awaited.get(&self.slot).is_some_and(|(number, _)| *number == self.number) {
            awaited.remove(&self.slot);
        }
    }
}

/// Connected machines and the data sockets they are opening. One per process.
pub struct RunnerHub {
    replica: String,
    pub(super) runners: Arc<dyn Repository<Runner>>,
    pub(super) leases: Arc<dyn LeaseStore>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// Counts connects and disconnects.
    changes: watch::Sender<u64>,
    awaited: Mutex<HashMap<Expected, (u64, oneshot::Sender<BoxSocket>)>>,
    opened: AtomicU64,
    /// Ends the data sockets of a machine that is revoked.
    trusted: Mutex<HashMap<String, CancellationToken>>,
    retired: CancellationToken,
}

fn presence_key(runner_id: &str) -> String {
    format!("runner-online:{runner_id}")
}

/// Whether a machine refused because it does not have the connection any more.
fn is_gone(refusal: &str) -> bool {
    refusal.contains("unknown connection") || refusal.contains("has ended")
}

impl RunnerHub {
    /// `replica` names this process.
    pub fn new(replica: &str, runners: Arc<dyn Repository<Runner>>, leases: Arc<dyn LeaseStore>) -> Self {
        Self {
            replica: replica.into(),
            runners,
            leases,
            sessions: Mutex::default(),
            changes: watch::Sender::new(0),
            awaited: Mutex::default(),
            opened: AtomicU64::new(0),
            trusted: Mutex::default(),
            retired: CancellationToken::new(),
        }
    }

    pub(super) fn session(&self, runner_id: &str) -> Option<Arc<Session>> {
        lock(&self.sessions).get(runner_id).cloned()
    }

    /// Whether this process has the machine's control socket. Only then can
    /// its steps use the machine.
    pub fn is_here(&self, runner_id: &str) -> bool {
        lock(&self.sessions).contains_key(runner_id)
    }

    /// Whether any replica has it.
    pub async fn is_online(&self, runner_id: &str) -> Result<bool> {
        Ok(self.is_here(runner_id) || !self.leases.inspect(&presence_key(runner_id)).await?.0.is_empty())
    }

    /// Whether another replica has it, and so its steps cannot use it here.
    pub(crate) async fn is_elsewhere(&self, runner_id: &str) -> Result<bool> {
        let (holders, _) = self.leases.inspect(&presence_key(runner_id)).await?;
        Ok(!self.is_here(runner_id) && holders.iter().any(|lease| lease.holder != self.replica))
    }

    pub(crate) fn is_retired(&self) -> bool {
        self.retired.is_cancelled()
    }

    /// Make `session` the machine's control socket, in place of an older one.
    /// False when this process takes no machines any more.
    pub(super) fn attach(&self, session: &Arc<Session>) -> bool {
        let mut sessions = lock(&self.sessions);
        // Under the lock: `retire` empties the map once.
        if self.is_retired() {
            return false;
        }
        let old = sessions.insert(session.runner_id.clone(), Arc::clone(session));
        drop(sessions);
        if let Some(old) = old {
            old.close(CLOSE_SUPERSEDED);
        }
        self.changes.send_modify(|n| *n += 1);
        true
    }

    /// Whether `session` still speaks for its machine.
    pub(super) fn is_current(&self, session: &Arc<Session>) -> bool {
        lock(&self.sessions).get(&session.runner_id).is_some_and(|s| Arc::ptr_eq(s, session))
    }

    pub(super) fn detach(&self, session: &Arc<Session>) {
        let mut sessions = lock(&self.sessions);
        if sessions.get(&session.runner_id).is_some_and(|s| Arc::ptr_eq(s, session)) {
            sessions.remove(&session.runner_id);
        }
        drop(sessions);
        self.changes.send_modify(|n| *n += 1);
    }

    #[cfg(test)]
    pub(super) fn awaited(&self) -> usize {
        lock(&self.awaited).len()
    }

    /// Pretend the machine connected or disconnected.
    #[cfg(test)]
    pub(crate) fn set_here(&self, runner_id: &str, here: bool) {
        if here {
            assert!(self.attach(&Session::new(runner_id).0));
        } else {
            lock(&self.sessions).remove(runner_id);
            self.changes.send_modify(|n| *n += 1);
        }
    }

    /// Pretend the machine connected and does all it is asked. Returns that.
    #[cfg(test)]
    pub(crate) fn set_obedient(&self, runner_id: &str) -> Arc<Mutex<Vec<Value>>> {
        self.set_answering(runner_id, json!({ "result": {} }))
    }

    /// The same for one that says `answer` to everything.
    #[cfg(test)]
    pub(crate) fn set_answering(&self, runner_id: &str, answer: Value) -> Arc<Mutex<Vec<Value>>> {
        let (session, mut orders) = Session::new(runner_id);
        assert!(self.attach(&session));
        let asked: Arc<Mutex<Vec<Value>>> = Arc::default();
        let log = Arc::clone(&asked);
        tokio::spawn(async move {
            while let Some(message) = orders.messages.recv().await {
                let mut answer = answer.clone();
                answer["id"] = message["id"].clone();
                session.answered(&answer);
                lock(&log).push(message);
            }
        });
        asked
    }

    pub(super) async fn announce(&self, runner_id: &str) -> Result<()> {
        // Two replicas may both think they have it for a moment: no limit.
        self.leases.acquire(&presence_key(runner_id), &self.replica, u32::MAX, PRESENCE_TTL, Utc::now()).await.map(drop)
    }

    pub(super) async fn withdraw(&self, runner_id: &str) -> Result<()> {
        self.leases.release(&presence_key(runner_id), &self.replica).await
    }

    /// Close a revoked machine's sockets for good, those of its agents too.
    pub fn revoke(&self, runner_id: &str) {
        let session = lock(&self.sessions).remove(runner_id);
        lock(&self.awaited).retain(|(id, _), _| id != runner_id);
        if let Some(trust) = lock(&self.trusted).remove(runner_id) {
            trust.cancel();
        }
        if let Some(session) = session {
            session.close(CLOSE_REVOKED);
        }
        self.changes.send_modify(|n| *n += 1);
    }

    /// Hand every machine over to another process: close all sockets and take
    /// no new ones. Steps that use a machine are left hanging rather than
    /// failed: this process is about to exit, and the next one resumes them.
    pub fn retire(&self) {
        let mut sessions = lock(&self.sessions);
        self.retired.cancel();
        let sessions = std::mem::take(&mut *sessions);
        for session in sessions.into_values() {
            session.close(CLOSE_SUPERSEDED);
        }
    }

    /// Wait until the machine is connected to this process.
    pub async fn wait_here(&self, runner_id: &str, timeout: Duration) -> bool {
        let mut changes = self.changes.subscribe();
        let connected = async {
            while !self.is_here(runner_id) {
                if self.is_retired() || changes.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        if self.is_retired() {
            return std::future::pending().await;
        }
        tokio::time::timeout(timeout, connected).await.is_ok()
    }

    /// Ask a connected machine for something.
    pub async fn call(&self, runner_id: &str, method: &str, params: Value) -> Result<Value, CallError> {
        match self.session(runner_id) {
            Some(session) => session.request(method, params).await,
            None => Err(CallError::Offline),
        }
    }

    /// Have the machine behind `session` dial a data socket for an ACP connection.
    pub(super) async fn open(&self, session: &Session, resume: Option<&Resumption>) -> Result<Opened, DialError> {
        let runner_id = &session.runner_id;
        let connection_id = resume.map_or_else(|| Uuid::new_v4().simple().to_string(), |r| r.connection_id.clone());
        let slot = (runner_id.clone(), connection_id.clone());
        let (tx, rx) = oneshot::channel();
        let number = self.opened.fetch_add(1, Ordering::Relaxed);
        lock(&self.awaited).insert(slot.clone(), (number, tx));
        let _expecting = Expecting { hub: self, slot, number };
        let params = json!({
            "connection_id": connection_id, "last_seq": resume.map_or(0, |r| r.last_seq), "resume": resume.is_some(),
        });
        let socket = match session.request("_proxy/open", params).await {
            Ok(_) => tokio::time::timeout(DATA_SOCKET_TIMEOUT, rx)
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or_else(|| DialError::Retry(format!("runner {runner_id} did not open the data socket"))),
            Err(CallError::Refused(why)) if is_gone(&why) => Err(DialError::Lost(format!("runner {runner_id}: {why}"))),
            Err(error) => Err(DialError::Retry(format!("runner {runner_id}: {error}"))),
        };
        Ok(Opened { connection_id: Some(connection_id), socket: socket? })
    }

    /// Hand over a data socket to whoever asked for it; gives it back when
    /// nobody did.
    pub(super) fn offer(&self, runner_id: &str, connection_id: &str, socket: BoxSocket) -> Result<(), BoxSocket> {
        let slot = (runner_id.to_owned(), connection_id.to_owned());
        let Some((_, waiting)) = lock(&self.awaited).remove(&slot) else { return Err(socket) };
        // Also ends when the machines are handed over.
        let trust = lock(&self.trusted).entry(slot.0).or_insert_with(|| self.retired.child_token()).clone();
        waiting.send(Box::new(socket.take_until(Box::pin(trust.cancelled_owned()))))
    }

    /// Stop an agent on a machine, if it has not ended already. False when the machine did not confirm it: it
    /// may be gone, or connected to another process.
    pub async fn close_connection(&self, runner_id: &str, connection_id: &str) -> bool {
        let closed = self.call(runner_id, "_proxy/close", json!({ "connection_id": connection_id })).await;
        if let Err(error) = &closed {
            tracing::debug!(runner_id, connection_id, %error, "could not close an agent connection");
        }
        match closed {
            Ok(_) => true,
            Err(CallError::Refused(why)) => is_gone(&why),
            Err(_) => false,
        }
    }

    /// Note that the machine restarted while an agent worked: once, however
    /// many agents that stopped.
    pub(crate) async fn count_restart(&self, runner_id: &str) {
        if self.session(runner_id).is_some_and(|session| session.counted.swap(true, Ordering::Relaxed)) {
            return;
        }
        let change = |runner: &mut Runner| {
            runner.restarts_while_working = runner.restarts_while_working.saturating_add(1);
            runner.last_restart_while_working = Some(Utc::now());
            true
        };
        match edit(&*self.runners, runner_id, change).await {
            Ok(Some(runner)) => tracing::warn!(
                runner = runner_id,
                name = runner.title(),
                restarts = runner.restarts_while_working,
                "a runner restarted while an agent was working; it may have run out of memory"
            ),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(runner = runner_id, %error, "a runner restarted while an agent was working; not counted")
            }
        }
    }

    /// Remember, or with `None` forget, that an agent's account is out of quota.
    pub async fn set_limit(&self, runner_id: &str, agent: &str, limit: Option<AgentLimit>) -> Result<()> {
        if !is_agent_name(agent) {
            return Ok(());
        }
        let change = |runner: &mut Runner| match &limit {
            Some(limit) => {
                runner.limits.insert(agent.to_owned(), limit.clone());
                true
            }
            None => runner.limits.remove(agent).is_some(),
        };
        edit(&*self.runners, runner_id, change).await.map(drop)
    }

    /// Remember what an agent said about its account's quota.
    pub async fn set_quota(&self, runner_id: &str, agent: &str, meters: Vec<QuotaMeter>) -> Result<()> {
        if !is_agent_name(agent) {
            return Ok(());
        }
        let change = |runner: &mut Runner| {
            let new = runner.quota.get(agent) != Some(&meters);
            runner.quota.insert(agent.to_owned(), meters.clone());
            new
        };
        edit(&*self.runners, runner_id, change).await.map(drop)
    }

    /// The limit an agent is under now. One without a reset time is believed
    /// for a while; then a step may try.
    pub fn limit_of<'a>(runner: &'a Runner, agent: &str, now: DateTime<Utc>) -> Option<&'a AgentLimit> {
        let recent = |l: &&AgentLimit| l.until.is_some() || l.updated_at.is_some_and(|at| at > now - UNKNOWN_RESET);
        runner.active_limit(agent, now).filter(recent)
    }

    /// Opens agent connections on a machine, waiting `wait` for it to be here.
    pub fn dial(self: &Arc<Self>, runner_id: &str, wait: Duration) -> RunnerDial {
        RunnerDial::new(Arc::clone(self), runner_id, wait)
    }
}

impl From<CallError> for Error {
    fn from(error: CallError) -> Self {
        match error {
            CallError::Refused(why) => Self::Upstream(why),
            other => Self::Unavailable(other.to_string()),
        }
    }
}

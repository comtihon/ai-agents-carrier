//! Opens agent connections on a machine, and tells why one is lost.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::time::Instant;

use super::hub::{lock, Session};
use super::RunnerHub;
use crate::acp::{Dial, DialError, Opened, Restart, Resumption};

/// How often a step that waits for a machine checks that it still exists.
const CHECK_EVERY: Duration = Duration::from_secs(10);
/// A proxy that runs on keeps an agent nobody is connected to at least this
/// long: its `idle_timeout_s` (10 minutes unless configured), less the time in
/// which carrier may not have noticed yet that the socket is gone.
const KEPT_FOR: Duration = Duration::from_secs(8 * 60);

/// The connection as it was last open.
struct Held {
    /// The control socket the machine had then.
    session: Arc<Session>,
    /// When it was first asked to resume since.
    lost_at: Option<Instant>,
}

/// See [`RunnerHub::dial`]. For one logical connection.
pub struct RunnerDial {
    hub: Arc<RunnerHub>,
    runner_id: String,
    wait: Duration,
    /// `None` until this process has had it open: what became of a connection
    /// of an earlier process is not known.
    held: Mutex<Option<Held>>,
}

impl RunnerDial {
    pub(super) fn new(hub: Arc<RunnerHub>, runner_id: &str, wait: Duration) -> Self {
        Self { hub, runner_id: runner_id.into(), wait, held: Mutex::default() }
    }

    async fn open(&self, session: Arc<Session>, resume: Option<&Resumption>) -> Result<Opened, DialError> {
        match self.hub.open(&session, resume).await {
            Ok(opened) => {
                *lock(&self.held) = Some(Held { session, lost_at: None });
                Ok(opened)
            }
            Err(DialError::Lost(why)) => Err(self.lost(&session, why)),
            Err(error) => Err(error),
        }
    }

    /// Why the machine, connected with `session`, refused to resume. A proxy
    /// that no longer knows the connection has ended it or is a new process.
    /// It ends one by itself only after its idle time, and a new process has a
    /// new control socket.
    fn lost(&self, session: &Arc<Session>, why: String) -> DialError {
        match &*lock(&self.held) {
            Some(held) if why.contains("unknown connection") && !Arc::ptr_eq(&held.session, session) => {
                let certain = held.lost_at.is_some_and(|at| at.elapsed() < KEPT_FOR);
                DialError::Restarted(Restart { certain, detail: why })
            }
            _ => DialError::Lost(why),
        }
    }
}

#[async_trait]
impl Dial for RunnerDial {
    async fn dial(&self, resume: Option<&Resumption>) -> Result<Opened, DialError> {
        if let Some(held) = &mut *lock(&self.held) {
            held.lost_at.get_or_insert_with(Instant::now);
        }
        let (id, deadline) = (&self.runner_id, Instant::now() + self.wait);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if self.hub.wait_here(id, left.min(CHECK_EVERY)).await {
                if let Some(session) = self.hub.session(id) {
                    return self.open(session, resume).await;
                }
            }
            // It may have been revoked, here or on another replica.
            if matches!(self.hub.runners.get(id).await, Ok(None)) {
                return Err(DialError::Lost(format!("runner {id} was disconnected in carrier")));
            }
            if Instant::now() >= deadline {
                let seconds = self.wait.as_secs();
                return Err(DialError::Retry(format!("runner {id} did not come online within {seconds}s")));
            }
        }
    }
}

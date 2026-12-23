//! Rolling deploys on platforms that start the new process before stopping
//! the old one: the newest process that gets traffic serves, older ones hand
//! over. Runner sockets live in one process, so two must not serve at once.
//!
//! 1. Claim: take the next generation, but while an older one is alive only
//!    once a real request arrived here. A process without traffic (a revision
//!    deployed on the side) never displaces the one that serves.
//! 2. Wait until older generations have handed over, look dead, or the time
//!    is up; then activate.
//! 3. Watch for a newer generation; hand over to it and return, so that the
//!    process can exit. A process never claims twice.
//!
//! When instances displace each other over and over, the churn breaker makes
//! them stop claiming and yielding until an operator has looked.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::KeyValueStore;
use carrier_core::{json, Error, Result, Value};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Every generation ever claimed within the churn window, and the newest.
const CLAIMS: &str = "instance_claims";
/// Heartbeats of generations that have not handed over.
const LIVE: &str = "instance_live";

/// What a process does when it starts and stops being the serving one.
#[async_trait]
pub trait InstanceRole: Send + Sync {
    /// Start the scheduler, run recovery and everything else only one process
    /// may do.
    async fn activate(&self) -> Result<()>;
    /// Stop it and send runners to the new process.
    async fn hand_over(&self) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceIdentity {
    pub instance_id: String,
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub host: String,
}

#[derive(Debug, Clone)]
pub struct InstanceConfig {
    /// Services sharing a database do not displace each other.
    pub service: String,
    pub claim_delay: Duration,
    pub poll: Duration,
    pub heartbeat: Duration,
    /// Longest wait for older generations.
    pub handover_timeout: Duration,
    /// Claims allowed within `churn_window`; 0 = no breaker.
    pub churn_max_claims: usize,
    pub churn_window: Duration,
}

impl Default for InstanceConfig {
    fn default() -> Self {
        Self {
            service: "carrier".into(),
            claim_delay: Duration::from_secs(10),
            poll: Duration::from_secs(5),
            heartbeat: Duration::from_secs(15),
            handover_timeout: Duration::from_secs(60),
            churn_max_claims: 4,
            churn_window: Duration::from_secs(900),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    /// Not claimed yet, possibly waiting for traffic.
    Starting,
    /// The churn breaker tripped before the claim.
    Passive,
    /// Claimed; older generations are handing over.
    Waiting,
    Active,
    Yielded,
    Stopped,
}

#[derive(Serialize, Deserialize)]
struct Mark {
    at: DateTime<Utc>,
    #[serde(flatten)]
    by: InstanceIdentity,
}

struct Snapshot {
    claims: BTreeMap<u64, Mark>,
    live: BTreeMap<u64, Mark>,
}

impl Snapshot {
    fn newest(&self) -> u64 {
        self.claims.keys().next_back().copied().unwrap_or_default()
    }
}

struct Position {
    state: InstanceState,
    generation: Option<u64>,
    churning: bool,
}

/// The life of one process among its predecessors and successors.
pub struct InstanceTakeover {
    store: Arc<dyn KeyValueStore>,
    identity: InstanceIdentity,
    config: InstanceConfig,
    role: Arc<dyn InstanceRole>,
    traffic: CancellationToken,
    position: Mutex<Position>,
    started: (Instant, DateTime<Utc>),
}

impl InstanceTakeover {
    pub fn new(
        store: Arc<dyn KeyValueStore>,
        identity: InstanceIdentity,
        config: InstanceConfig,
        role: Arc<dyn InstanceRole>,
    ) -> Self {
        Self {
            store,
            identity,
            config,
            role,
            traffic: CancellationToken::new(),
            position: Mutex::new(Position { state: InstanceState::Starting, generation: None, churning: false }),
            started: (Instant::now(), Utc::now()),
        }
    }

    /// Call for every request that is neither a probe nor from this process.
    pub fn saw_traffic(&self) {
        self.traffic.cancel();
    }

    pub fn state(&self) -> InstanceState {
        self.with_position(|p| p.state)
    }

    fn with_position<T>(&self, read: impl FnOnce(&mut Position) -> T) -> T {
        read(&mut self.position.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn now(&self) -> DateTime<Utc> {
        self.started.1 + TimeDelta::from_std(self.started.0.elapsed()).unwrap_or_default()
    }

    /// Returns once this process has handed over to a newer one; exit then.
    pub async fn run(&self) {
        tokio::time::sleep(self.config.claim_delay).await;
        self.await_permission().await;
        let generation = self.claim().await;
        if !self.await_hand_over(generation).await {
            return self.hand_over(generation).await;
        }
        self.with_position(|p| p.state = InstanceState::Active);
        if let Err(error) = self.role.activate().await {
            tracing::error!(%error, "starting the active instance's background work failed");
        }
        self.watch(generation).await;
        self.hand_over(generation).await;
    }

    /// Graceful shutdown: a successor need not wait for the heartbeat to age.
    pub async fn stop(&self) {
        let generation = self.with_position(|p| {
            let held = matches!(p.state, InstanceState::Waiting | InstanceState::Active);
            if held {
                p.state = InstanceState::Stopped;
            }
            p.generation.filter(|_| held)
        });
        if let Some(generation) = generation {
            self.let_go(generation).await;
        }
    }

    // ── phases ──────────────────────────────────────────────────────────

    async fn await_permission(&self) {
        let mut told = false;
        loop {
            match self.read().await {
                // Nobody serves: claiming displaces no one.
                Ok(seen) if self.alive_below(&seen, u64::MAX).is_empty() => return,
                Ok(seen) if self.is_churning(&seen, self.config.churn_max_claims.saturating_sub(1)) => {
                    self.with_position(|p| p.state = InstanceState::Passive);
                }
                Ok(_) if self.traffic.is_cancelled() => return,
                Ok(_) if !told => {
                    told = true;
                    tracing::info!("not claiming yet: no request has reached this instance; the old one keeps serving");
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "could not read the instance generations"),
            }
            tokio::time::sleep(self.config.poll).await;
        }
    }

    async fn claim(&self) -> u64 {
        loop {
            match self.try_claim().await {
                Ok(Some(generation)) => {
                    self.with_position(|p| {
                        p.generation = Some(generation);
                        p.state = InstanceState::Waiting;
                    });
                    tracing::info!(generation, instance = %self.identity.instance_id, "claimed the next generation");
                    return generation;
                }
                // Another process took the number: try the next one.
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "claiming a generation failed; trying again");
                    tokio::time::sleep(self.config.poll).await;
                }
            }
        }
    }

    async fn try_claim(&self) -> Result<Option<u64>> {
        let seen = self.read().await?;
        let generation = seen.newest() + 1;
        if !self.store.set_once(&self.space(CLAIMS), &generation.to_string(), self.mark(), None).await? {
            return Ok(None);
        }
        self.beat(generation).await?;
        let expired = |mark: &Mark| self.age(mark) > self.config.churn_window;
        for (old, _) in seen.claims.iter().filter(|(_, mark)| expired(mark)) {
            self.store.delete(&self.space(CLAIMS), &old.to_string()).await?;
        }
        Ok(Some(generation))
    }

    /// False when a newer process claimed meanwhile.
    async fn await_hand_over(&self, generation: u64) -> bool {
        let deadline = Instant::now() + self.config.handover_timeout;
        loop {
            match self.read().await {
                Ok(seen) if self.is_superseded(&seen, generation) => return false,
                Ok(seen) => {
                    let alive = self.alive_below(&seen, generation);
                    let late = Instant::now() >= deadline;
                    if !alive.is_empty() && late {
                        tracing::warn!(?alive, "older generations did not hand over in time; taking over anyway");
                    }
                    if alive.is_empty() || late {
                        for old in seen.live.keys().filter(|g| **g < generation) {
                            self.let_go(*old).await;
                        }
                        return true;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "could not read the instance generations");
                    if Instant::now() >= deadline {
                        return true;
                    }
                }
            }
            if let Err(error) = self.beat(generation).await {
                tracing::warn!(%error, "instance heartbeat failed");
            }
            tokio::time::sleep(self.config.poll).await;
        }
    }

    /// Returns when a newer generation exists.
    async fn watch(&self, generation: u64) {
        let mut last_beat = Instant::now();
        loop {
            tokio::time::sleep(self.config.poll).await;
            match self.read().await {
                Ok(seen) if self.is_superseded(&seen, generation) => return,
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "could not read the instance generations"),
            }
            if last_beat.elapsed() >= self.config.heartbeat && self.state() == InstanceState::Active {
                match self.beat(generation).await {
                    Ok(()) => last_beat = Instant::now(),
                    Err(error) => tracing::warn!(%error, "instance heartbeat failed"),
                }
            }
        }
    }

    async fn hand_over(&self, generation: u64) {
        tracing::warn!(generation, "a newer instance serves now; handing over");
        let was_active = self.with_position(|p| {
            let was = p.state;
            p.state = InstanceState::Yielded;
            was == InstanceState::Active
        });
        if was_active {
            if let Err(error) = self.role.hand_over().await {
                tracing::error!(%error, "handing over failed");
            }
        }
        self.let_go(generation).await;
    }

    // ── the shared record ───────────────────────────────────────────────

    fn space(&self, kind: &str) -> String {
        format!("{kind}:{}", self.config.service)
    }

    fn mark(&self) -> Value {
        json!(Mark { at: self.now(), by: self.identity.clone() })
    }

    async fn beat(&self, generation: u64) -> Result<()> {
        self.store.set(&self.space(LIVE), &generation.to_string(), self.mark(), None).await
    }

    /// Acknowledge a hand-over, or forget a dead generation.
    async fn let_go(&self, generation: u64) {
        if let Err(error) = self.store.delete(&self.space(LIVE), &generation.to_string()).await {
            tracing::warn!(generation, %error, "could not release the generation");
        }
    }

    async fn read(&self) -> Result<Snapshot> {
        Ok(Snapshot { claims: self.marks(&self.space(CLAIMS)).await?, live: self.marks(&self.space(LIVE)).await? })
    }

    async fn marks(&self, namespace: &str) -> Result<BTreeMap<u64, Mark>> {
        let mut marks = BTreeMap::new();
        for key in self.store.keys(namespace).await? {
            let Some(value) = self.store.get(namespace, &key).await? else { continue };
            if let Ok(generation) = key.parse() {
                marks.insert(generation, Mark::deserialize(value).map_err(Error::internal)?);
            }
        }
        Ok(marks)
    }

    fn age(&self, mark: &Mark) -> Duration {
        (self.now() - mark.at).to_std().unwrap_or_default()
    }

    fn alive_below(&self, seen: &Snapshot, generation: u64) -> Vec<u64> {
        let stale_after = 2 * self.config.heartbeat + self.config.poll;
        let alive = seen.live.iter().filter(|(g, mark)| **g < generation && self.age(mark) < stale_after);
        alive.map(|(g, _)| *g).collect()
    }

    fn is_superseded(&self, seen: &Snapshot, generation: u64) -> bool {
        seen.newest() > generation && !self.is_churning(seen, self.config.churn_max_claims)
    }

    /// Whether more than `limit` claims are recent. Stays true once it was.
    fn is_churning(&self, seen: &Snapshot, limit: usize) -> bool {
        if self.config.churn_max_claims == 0 {
            return false;
        }
        let recent = seen.claims.values().filter(|mark| self.age(mark) <= self.config.churn_window).count();
        self.with_position(|p| {
            if recent > limit && !p.churning {
                p.churning = true;
                tracing::error!(
                    recent,
                    "instances are displacing each other: this one no longer claims or yields; check the service's \
                     traffic split and instances"
                );
            }
            p.churning
        })
    }
}

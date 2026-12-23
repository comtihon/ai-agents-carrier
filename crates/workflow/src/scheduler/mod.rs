//! Fires the `cron` triggers of enabled workflows: the only ticker in carrier.
//!
//! Every replica polls. A fire is claimed with a lease and identified by its
//! time, which the run store accepts once per workflow, so it starts exactly
//! one run whichever replicas are up. What is stored per schedule exists only
//! while the schedule is on: one that was off starts from its next time.

mod spec;

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use carrier_core::model::{RunStatus, WorkflowDefinition};
use carrier_core::ports::{KeyValueStore, LeaseStore, Repository, RunFilter, RunStarter, RunStore, StartRun};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, SecondsFormat, SubsecRound, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::jitter;
pub use spec::{schedules_of, Misfire, Schedule};

/// Key-value namespace of [`Plan`]s, by schedule id.
const PLANS: &str = "schedules";
/// How long a replica may take over one fire before a peer repeats it.
const CLAIM_TTL: Duration = Duration::from_secs(120);
/// A fire that was claimed this often without finishing is given up.
const MAX_ATTEMPTS: u32 = 3;
/// How often definitions changed on other replicas are looked for.
const REFRESH_EVERY: TimeDelta = TimeDelta::seconds(30);
/// Unfinished runs looked at for `max_pending`.
const PENDING_LIMIT: u32 = 200;

pub struct SchedulerDeps {
    pub workflows: Arc<dyn Repository<WorkflowDefinition>>,
    pub runs: Arc<dyn RunStore>,
    pub leases: Arc<dyn LeaseStore>,
    pub values: Arc<dyn KeyValueStore>,
    pub starter: Arc<dyn RunStarter>,
}

#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    pub instance_id: String,
    pub poll: Duration,
    /// Lateness a fire may have unless its step says otherwise.
    pub misfire_grace: Duration,
}

impl SchedulerConfig {
    pub fn new(instance_id: impl Into<String>) -> Self {
        Self { instance_id: instance_id.into(), poll: Duration::from_secs(5), misfire_grace: Duration::from_secs(300) }
    }
}

/// A fire some replica is working on, or died working on.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Inflight {
    fire_at: DateTime<Utc>,
    attempt: u32,
}

/// The stored side of a schedule.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Plan {
    fingerprint: String,
    next_fire_at: Option<DateTime<Utc>>,
    #[serde(default)]
    inflight: Option<Inflight>,
    #[serde(default)]
    last_fire_at: Option<DateTime<Utc>>,
    #[serde(default)]
    last_result: Option<String>,
}

#[derive(Default)]
struct Known {
    /// With the time each is next worth looking at.
    schedules: BTreeMap<String, (Schedule, Option<DateTime<Utc>>)>,
    refreshed_at: Option<DateTime<Utc>>,
}

pub struct Scheduler {
    deps: SchedulerDeps,
    config: SchedulerConfig,
    known: Mutex<Known>,
}

impl Scheduler {
    pub fn new(deps: SchedulerDeps, config: SchedulerConfig) -> Self {
        Self { deps, config, known: Mutex::default() }
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Poll until `stop`.
    pub async fn run(&self, stop: CancellationToken) {
        loop {
            if let Err(error) = self.tick(Utc::now()).await {
                tracing::error!(%error, "schedule poll failed");
            }
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(jitter(self.config.poll)) => {}
            }
        }
    }

    /// A definition was saved or deleted here: look at it on the next poll.
    /// Other replicas notice within half a minute.
    pub fn workflows_changed(&self) {
        self.known().refreshed_at = None;
    }

    /// Make a schedule due at once, e.g. because the system it polls called.
    /// Its later fires keep their times. False when there is no such schedule.
    pub async fn fire_soon(&self, workflow_id: &str, step_id: &str) -> Result<bool> {
        let id = format!("cron:{workflow_id}:{step_id}");
        let Some(mut plan) = self.plan(&id).await? else { return Ok(false) };
        let now = Utc::now().trunc_subsecs(0);
        if plan.inflight.is_none() && plan.next_fire_at.is_none_or(|at| at > now) {
            plan.next_fire_at = Some(now);
            self.store(&id, &plan).await?;
        }
        if let Some((_, due)) = self.known().schedules.get_mut(&id) {
            *due = Some(now);
        }
        Ok(true)
    }

    /// Fire everything due at `now`; the run ids started here.
    pub async fn tick(&self, now: DateTime<Utc>) -> Result<Vec<String>> {
        let now = now.trunc_subsecs(0);
        let refreshed_at = self.known().refreshed_at;
        if refreshed_at.is_none_or(|at| now - at >= REFRESH_EVERY) {
            self.refresh(now).await?;
        }
        let due: Vec<(String, Schedule)> = self
            .known()
            .schedules
            .iter()
            .filter(|(_, (_, at))| at.is_some_and(|at| at <= now))
            .map(|(id, (schedule, _))| (id.clone(), schedule.clone()))
            .collect();
        let mut started = Vec::new();
        for (id, schedule) in due {
            match self.fire(&id, &schedule, now).await {
                Ok(run) => started.extend(run),
                Err(error) => tracing::error!(schedule = %id, %error, "firing failed"),
            }
        }
        Ok(started)
    }

    // ── definitions ─────────────────────────────────────────────────────

    async fn refresh(&self, now: DateTime<Utc>) -> Result<()> {
        // Plans first: one whose workflow is missing from the later list is
        // really off, not just switched on in between.
        let stored = self.deps.values.keys(PLANS).await?;
        let mut schedules = BTreeMap::new();
        for workflow in self.deps.workflows.list().await?.iter().filter(|w| w.enabled) {
            match schedules_of(workflow) {
                Ok(found) => schedules.extend(found.into_iter().map(|s| (s.id(), (s, None)))),
                Err(error) => tracing::warn!(workflow = %workflow.id, %error, "schedule ignored"),
            }
        }
        let on: HashSet<&String> = schedules.keys().collect();
        for id in stored.iter().filter(|id| !on.contains(id)) {
            self.deps.values.delete(PLANS, id).await?;
        }
        for (id, (schedule, due)) in &mut schedules {
            *due = match self.plan(id).await? {
                Some(plan) if plan.inflight.is_some() => Some(now),
                Some(plan) if plan.fingerprint == schedule.fingerprint => plan.next_fire_at,
                previous => self.plan_anew(id, schedule, previous, now).await?,
            };
        }
        *self.known() = Known { schedules, refreshed_at: Some(now) };
        Ok(())
    }

    /// Plan from now: a new, retimed or re-enabled schedule catches nothing up.
    async fn plan_anew(
        &self,
        id: &str,
        schedule: &Schedule,
        previous: Option<Plan>,
        now: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        let next_fire_at = schedule.next_after(now);
        let (last_fire_at, last_result) = previous.map(|p| (p.last_fire_at, p.last_result)).unwrap_or_default();
        let fingerprint = schedule.fingerprint.clone();
        self.store(id, &Plan { fingerprint, next_fire_at, inflight: None, last_fire_at, last_result }).await?;
        Ok(next_fire_at)
    }

    async fn plan(&self, id: &str) -> Result<Option<Plan>> {
        let stored = self.deps.values.get(PLANS, id).await?;
        stored.map(|plan| Plan::deserialize(plan).map_err(Error::internal)).transpose()
    }

    async fn store(&self, id: &str, plan: &Plan) -> Result<()> {
        self.deps.values.set(PLANS, id, json!(plan), None).await
    }

    // ── one fire ────────────────────────────────────────────────────────

    async fn fire(&self, id: &str, schedule: &Schedule, now: DateTime<Utc>) -> Result<Option<String>> {
        let lease = format!("schedule:{id}");
        let owner = &self.config.instance_id;
        let claimed = self.deps.leases.acquire(&lease, owner, 1, CLAIM_TTL, now).await?;
        let result = if claimed { self.fire_claimed(id, schedule, now).await } else { Ok(None) };
        // Without the claim this leaves the queue for it: the peer that has it
        // does the work.
        self.deps.leases.release(&lease, owner).await?;
        result
    }

    async fn fire_claimed(&self, id: &str, schedule: &Schedule, now: DateTime<Utc>) -> Result<Option<String>> {
        let Some(mut plan) = self.plan(id).await? else {
            // Switched off since the last refresh.
            self.set_due(id, None);
            return Ok(None);
        };
        if plan.inflight.is_none() && plan.fingerprint != schedule.fingerprint {
            let due = self.plan_anew(id, schedule, Some(plan), now).await?;
            self.set_due(id, due);
            return Ok(None);
        }
        let Some(inflight) = self.next_fire(id, schedule, &mut plan, now) else {
            self.store(id, &plan).await?;
            self.set_due(id, plan.next_fire_at);
            return Ok(None);
        };
        plan.inflight = Some(inflight.clone());
        self.store(id, &plan).await?;

        let outcome = self.start(schedule, inflight.fire_at, now).await;
        let (result, run_id) = match outcome {
            Ok(Ok(run_id)) => (format!("started run {run_id}"), Some(run_id)),
            Ok(Err(skipped)) => (format!("skipped: {skipped}"), None),
            // Kept in flight: the next poll tries again.
            Err(error) if error.is_transient() => return Err(error),
            Err(error) => {
                tracing::error!(schedule = %id, %error, "the scheduled run could not be started");
                (format!("error: {error}"), None)
            }
        };
        plan.inflight = None;
        plan.last_fire_at = Some(inflight.fire_at);
        plan.last_result = Some(result);
        self.store(id, &plan).await?;
        self.set_due(id, plan.next_fire_at);
        Ok(run_id)
    }

    /// The fire to work on now, if any; plans the one after it.
    fn next_fire(&self, id: &str, schedule: &Schedule, plan: &mut Plan, now: DateTime<Utc>) -> Option<Inflight> {
        if let Some(Inflight { fire_at, attempt }) = plan.inflight.take() {
            if attempt < MAX_ATTEMPTS {
                tracing::warn!(schedule = %id, %fire_at, "repeating a fire that did not finish");
                return Some(Inflight { fire_at, attempt: attempt + 1 });
            }
            tracing::error!(schedule = %id, %fire_at, attempt, "gave a fire up");
            plan.last_result = Some(format!("abandoned: fire claimed {attempt} times without finishing"));
            return None;
        }
        let planned = plan.next_fire_at.filter(|at| *at <= now)?;
        let (fire_at, next) = schedule.coalesce(planned, now);
        plan.next_fire_at = next;
        let default_grace = TimeDelta::from_std(self.config.misfire_grace).unwrap_or(TimeDelta::MAX);
        let grace = schedule.misfire_grace.unwrap_or(default_grace);
        if now - fire_at > grace && schedule.misfire == Misfire::Skip {
            tracing::warn!(schedule = %id, %fire_at, "missed a fire (misfire=skip)");
            plan.last_result = Some("skipped: misfire".into());
            return None;
        }
        Some(Inflight { fire_at, attempt: 1 })
    }

    fn set_due(&self, id: &str, due: Option<DateTime<Utc>>) {
        if let Some((_, at)) = self.known().schedules.get_mut(id) {
            *at = due;
        }
    }

    /// The run id, or why no run was started on purpose.
    async fn start(
        &self,
        schedule: &Schedule,
        fire_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<std::result::Result<String, String>> {
        let id = schedule.id();
        if schedule.max_pending > 0 {
            let pending = self.unfinished(schedule, &format!("{id}:")).await?;
            if pending >= schedule.max_pending as usize {
                return Ok(Err(format!("{pending} earlier run(s) still running or waiting")));
            }
        }
        let iso = |at: DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::AutoSi, false);
        let info = json!({
            "triggered_at": iso(now), "type": "cron", "scheduled_at": iso(fire_at), "step_id": schedule.step_id,
        });
        let request = StartRun {
            workflow_id: schedule.workflow_id.clone(),
            user_request: schedule.request(now),
            state: Object::from_iter([("trigger_info".to_owned(), Value::clone(&info))]),
            trigger_message_id: Some(format!("{id}:{}", iso(fire_at))),
            ..StartRun::default()
        };
        match self.deps.starter.start(request).await {
            Ok(run_id) => Ok(Ok(run_id)),
            // This fire's run exists, or the workflow was switched off.
            Err(Error::Conflict(reason)) => Ok(Err(reason)),
            Err(error) => Err(error),
        }
    }

    async fn unfinished(&self, schedule: &Schedule, key_prefix: &str) -> Result<usize> {
        let filter = RunFilter {
            workflow_ids: Some(vec![schedule.workflow_id.clone()]),
            statuses: RunStatus::INCOMPLETE.to_vec(),
            limit: PENDING_LIMIT,
            ..RunFilter::default()
        };
        let (runs, _) = self.deps.runs.list(&filter).await?;
        let of_this_step = |key: &String| key.starts_with(key_prefix);
        Ok(runs.iter().filter(|r| r.trigger_message_id.as_ref().is_some_and(of_this_step)).count())
    }
}

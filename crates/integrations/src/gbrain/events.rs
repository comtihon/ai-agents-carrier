//! gbrain's outbox: `gbrain.poll_events` starts a run for each new event, and
//! a signed wake push makes carrier look right away.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::{KeyValueStore, MaintenanceJob, Repository, RunStarter, StartRun};
use carrier_core::step::Step;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_steps::triggers::{TRIGGER_INFO, TRIGGER_PAYLOAD};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::brain::{Brain, GLOBAL};
use super::brains::BrainRef;
use super::client::{BrainCall, BrainClient};
use super::jobs::{first_server_phase, Place, ServerJobs};
use super::steps::TRIGGER_TYPE;
use super::NAMESPACE;
use crate::shared::claims::Claims;
use crate::shared::json::{first_text, items, text};
use crate::shared::signature;

const PAGE_LIMIT: usize = 100;
/// Pages read for one trigger per pass; the rest waits for the next pass.
const MAX_PAGES: usize = 10;
const DEFAULT_INTERVAL: f64 = 60.0;
const MIN_INTERVAL: f64 = 5.0;
/// A pass of one trigger that takes longer is taken for dead.
const LEASE: Duration = Duration::from_secs(300);
const WAKE_WINDOW: i64 = 300;
/// A little longer than a timestamp stays acceptable.
const NONCE_TTL: Duration = Duration::from_secs(600);
const STATE_PREFIX: &str = "events:";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StartFrom {
    /// Skip what is in the outbox already.
    #[default]
    Latest,
    /// Replay what gbrain still keeps.
    Earliest,
}

/// The fields of a `gbrain_events` step.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct Trigger {
    #[serde(default)]
    brain: Option<String>,
    #[serde(default)]
    types: Option<Vec<String>>,
    #[serde(default)]
    poll_interval_s: Value,
    #[serde(default)]
    start_from: Option<StartFrom>,
}

impl Trigger {
    pub fn of(step: &Step) -> Result<Self> {
        let trigger: Self = step.parse()?;
        let invalid = |why: &str| Error::Invalid(format!("step '{}': gbrain_events poll_interval_s {why}", step.id));
        if !trigger.poll_interval_s.is_null() {
            let interval = text(&trigger.poll_interval_s).trim().parse::<f64>();
            if interval.map_err(|_| invalid("must be a number"))? < MIN_INTERVAL {
                return Err(invalid("must be at least 5"));
            }
        }
        Ok(trigger)
    }

    fn interval_ms(&self) -> i64 {
        (text(&self.poll_interval_s).trim().parse::<f64>().unwrap_or(DEFAULT_INTERVAL) * 1000.0) as i64
    }
}

/// How far a trigger has read.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Position {
    cursor: Option<String>,
    /// Whether what was there before the trigger has been skipped.
    initialized: bool,
    polled_at_ms: i64,
}

#[derive(Debug, Default, Serialize)]
struct Summary {
    triggers: u32,
    polled: u32,
    started: u32,
    errors: u32,
}

/// Starts runs from gbrain's events.
pub struct BrainEvents {
    jobs: Arc<ServerJobs>,
    workflows: Arc<dyn Repository<WorkflowDefinition>>,
    starter: Arc<dyn RunStarter>,
    store: Arc<dyn KeyValueStore>,
    claims: Claims,
}

/// Headers of a wake push.
#[derive(Debug, Clone, Copy, Default)]
pub struct WakeHeaders<'a> {
    /// `X-Gbrain-Timestamp`.
    pub timestamp: Option<&'a str>,
    /// `X-Gbrain-Nonce`.
    pub nonce: Option<&'a str>,
    /// `X-Gbrain-Signature`.
    pub signature: Option<&'a str>,
}

/// Answer to a wake push.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WakeAccepted {
    /// Always true.
    pub accepted: bool,
    /// The brain whose outbox is read.
    pub brain_id: String,
    /// Triggers that look now.
    pub triggers: usize,
}

struct Due {
    workflow: WorkflowDefinition,
    step: Step,
    trigger: Trigger,
}

impl Due {
    fn key(&self) -> String {
        format!("{}:{}", self.workflow.id, self.step.id)
    }

    fn brain(&self) -> BrainRef {
        BrainRef::from(self.trigger.brain.as_deref().unwrap_or_default())
    }
}

impl BrainEvents {
    /// `store` remembers how far each trigger has read.
    pub fn new(
        jobs: Arc<ServerJobs>,
        workflows: Arc<dyn Repository<WorkflowDefinition>>,
        starter: Arc<dyn RunStarter>,
        store: Arc<dyn KeyValueStore>,
    ) -> Self {
        Self { jobs, workflows, starter, claims: Claims::new(Arc::clone(&store), NAMESPACE), store }
    }

    async fn triggers(&self) -> Result<Vec<Due>> {
        let mut found = Vec::new();
        for workflow in self.workflows.list().await?.into_iter().filter(|w| w.enabled) {
            for step in workflow.steps.iter().filter(|s| s.kind == TRIGGER_TYPE) {
                match Trigger::of(step) {
                    Ok(trigger) => found.push(Due { workflow: workflow.clone(), step: step.clone(), trigger }),
                    Err(error) => tracing::warn!(workflow = workflow.id, %error, "a gbrain trigger is skipped"),
                }
            }
        }
        Ok(found)
    }

    /// `None`: the server-wide job of the workflow is enabled for no brain, so
    /// a run would only be skipped.
    async fn brain_of(&self, due: &Due) -> Result<Option<Arc<Brain>>> {
        let (team, named) = (due.workflow.ownership.team_id.as_deref(), due.brain());
        match first_server_phase(&due.workflow).filter(|_| named == BrainRef::Server) {
            Some(phase) => Ok(match self.jobs.place(team, &named, phase).await? {
                Place::At(brain) => Some(brain),
                Place::Nowhere(_) => None,
            }),
            None => self.jobs.brains().for_step(team, &named).await.map(Some),
        }
    }

    /// Look for events of every trigger whose interval has passed.
    async fn poll_due(&self) -> Result<Summary> {
        let triggers = self.triggers().await?;
        let mut summary = Summary::default();
        for due in &triggers {
            summary.triggers += 1;
            self.poll(due, false, &mut summary).await;
        }
        self.forget_all_but(&triggers).await?;
        Ok(summary)
    }

    /// A deleted trigger that comes back starts anew.
    async fn forget_all_but(&self, triggers: &[Due]) -> Result<()> {
        // A trigger that is only switched off goes on where it was.
        let mut known: Vec<String> = triggers.iter().map(Due::key).collect();
        for workflow in self.workflows.list().await? {
            let steps = workflow.steps.iter().filter(|s| s.kind == TRIGGER_TYPE);
            known.extend(steps.map(|s| format!("{}:{}", workflow.id, s.id)));
        }
        for key in self.store.keys(NAMESPACE).await? {
            if key.strip_prefix(STATE_PREFIX).is_some_and(|trigger| !known.iter().any(|k| k == trigger)) {
                self.store.delete(NAMESPACE, &key).await?;
            }
        }
        Ok(())
    }

    async fn poll(&self, due: &Due, now: bool, summary: &mut Summary) {
        match self.poll_one(due, now).await {
            Ok(None) => {}
            Ok(Some(started)) => {
                summary.polled += 1;
                summary.started += started;
            }
            Err(error) => {
                summary.errors += 1;
                tracing::warn!(workflow = due.workflow.id, step = due.step.id, %error, "reading gbrain events failed");
            }
        }
    }

    /// `None` when it is not due, or being read by another replica.
    async fn poll_one(&self, due: &Due, now: bool) -> Result<Option<u32>> {
        let lease = format!("poll:{}", due.key());
        if !self.claims.claim(&lease, LEASE).await? {
            return Ok(None);
        }
        let read = self.read(due, now).await;
        self.claims.release(&lease).await?;
        read
    }

    async fn read(&self, due: &Due, now: bool) -> Result<Option<u32>> {
        let key = format!("{STATE_PREFIX}{}", due.key());
        let stored = self.store.get(NAMESPACE, &key).await?;
        let mut position = match stored.and_then(|v| Position::deserialize(v).ok()) {
            Some(position) => position,
            None => {
                Position { initialized: due.trigger.start_from == Some(StartFrom::Earliest), ..Position::default() }
            }
        };
        let time = Utc::now().timestamp_millis();
        if !now && time - position.polled_at_ms < due.trigger.interval_ms() {
            return Ok(None);
        }
        position.polled_at_ms = time;
        let Some(brain) = self.brain_of(due).await? else { return Ok(None) };
        let client = brain.client().await?;
        let read = self.read_pages(due, &brain, &client, &key, &mut position).await;
        self.save(&key, &position).await?;
        read.map(Some)
    }

    async fn save(&self, key: &str, position: &Position) -> Result<()> {
        self.store.set(NAMESPACE, key, json!(position), None).await
    }

    async fn read_pages(
        &self,
        due: &Due,
        brain: &Brain,
        client: &BrainClient,
        key: &str,
        position: &mut Position,
    ) -> Result<u32> {
        let types = due.trigger.types.as_deref().unwrap_or_default();
        let mut started = 0;
        for _ in 0..MAX_PAGES {
            let arguments = Object::from_iter([
                ("after".to_owned(), json!(position.cursor)),
                ("limit".to_owned(), json!(PAGE_LIMIT)),
                ("types".to_owned(), if types.is_empty() { Value::Null } else { json!(types) }),
            ]);
            let page = client.call("list_events", &arguments, BrainCall::default()).await?;
            let events = items(&page["events"]);
            let next = Some(text(&page["next_cursor"])).filter(|c| !c.is_empty());
            if !position.initialized {
                let last = events.last().map(|e| text(&e["cursor"])).filter(|c| !c.is_empty());
                position.initialized = events.is_empty() || next.is_none();
                position.cursor = next.or(last).or(position.cursor.take());
                if position.initialized {
                    break;
                }
                continue;
            }
            for event in events {
                let kind = text(&event["type"]);
                if types.is_empty() || types.contains(&kind) {
                    started += u32::from(self.start(due, brain, event).await?);
                }
                let cursor = text(&event["cursor"]);
                if !cursor.is_empty() {
                    position.cursor = Some(cursor);
                }
                // Kept after every event: a pass that dies repeats one at most.
                self.save(key, position).await?;
            }
            let more = next.is_some() && events.len() >= PAGE_LIMIT;
            position.cursor = next.or(position.cursor.take());
            if !more {
                break;
            }
        }
        Ok(started)
    }

    async fn start(&self, due: &Due, brain: &Brain, event: &Value) -> Result<bool> {
        let id = first_text([&event["idempotency_key"], &event["id"]]);
        if id.trim().is_empty() {
            tracing::warn!(workflow = due.workflow.id, "a gbrain event without id was skipped");
            return Ok(false);
        }
        let (kind, source) = (text(&event["type"]), text(&event["source_id"]));
        let mut request = format!("gbrain event {}", if kind.is_empty() { "?" } else { &kind });
        if !source.is_empty() {
            request.push_str(&format!(" (source {source})"));
        }
        let info = json!({
            "source": "gbrain", "type": event["type"], "event_id": event["id"], "event_key": id.trim(),
            "brain": brain.id(), "step_id": due.step.id,
        });
        let start = StartRun {
            workflow_id: due.workflow.id.clone(),
            user_request: request,
            state: Object::from_iter([(TRIGGER_PAYLOAD.to_owned(), event.clone()), (TRIGGER_INFO.to_owned(), info)]),
            trigger_message_id: Some(format!("gbrain:{}", id.trim())),
            ..StartRun::default()
        };
        match self.starter.start(start).await {
            Ok(run) => {
                tracing::info!(run, workflow = due.workflow.id, kind, "a gbrain event started a run");
                Ok(true)
            }
            // Started before, or switched off since.
            Err(Error::Conflict(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// `POST /integrations/gbrain/wake`: check the push and look for events of
    /// its brain now, in the background. The push carries no work itself.
    pub async fn accept_wake(self: &Arc<Self>, headers: WakeHeaders<'_>, body: &[u8]) -> Result<WakeAccepted> {
        let refused = |why: &str| Error::Unauthorized(why.to_owned());
        let WakeHeaders { timestamp: Some(timestamp), nonce: Some(nonce), signature: Some(given) } = headers else {
            return Err(refused("missing X-Gbrain-Timestamp, X-Gbrain-Nonce or X-Gbrain-Signature"));
        };
        if nonce.len() > 128 {
            return Err(refused("X-Gbrain-Nonce is too long"));
        }
        let sent: f64 = timestamp.parse().map_err(|_| refused("X-Gbrain-Timestamp is not a number of seconds"))?;
        if ((Utc::now().timestamp() as f64) - sent).abs() > WAKE_WINDOW as f64 || !sent.is_finite() {
            return Err(refused("X-Gbrain-Timestamp is outside the 300 s window"));
        }
        let payload: Value = match body.is_empty() {
            true => json!({}),
            false => serde_json::from_slice(body).map_err(|_| Error::BadRequest("body is not JSON".into()))?,
        };
        if !payload.is_object() {
            return Err(Error::BadRequest("body must be a JSON object".into()));
        }
        let id = Some(text(&payload["brain_id"]).trim().to_owned()).filter(|id| !id.is_empty());
        let id = id.unwrap_or_else(|| GLOBAL.into());
        let brains = self.jobs.brains();
        let brain = if id == GLOBAL { Arc::clone(brains.global()) } else { brains.team(&id).await };
        let secret = brain.usable().await.map(|active| active.wake_secret.clone()).unwrap_or_default();
        let message = [timestamp.as_bytes(), b".", nonce.as_bytes(), b".", body].concat();
        // An unknown brain gets the answer of a bad signature.
        if !signature::valid(&secret, &message, given) {
            return Err(refused("invalid wake signature"));
        }
        if !self.claims.claim(&format!("wake:{id}:{nonce}"), NONCE_TTL).await? {
            return Err(refused("X-Gbrain-Nonce was already used"));
        }
        let mut woken = Vec::new();
        for due in self.triggers().await? {
            let Ok(Some(of_trigger)) = self.brain_of(&due).await else { continue };
            // gbrain names one brain, whoever its server-wide jobs run for.
            let same_server = due.brain() == BrainRef::Server && of_trigger.server().await == brain.server().await;
            if of_trigger.id() == id || same_server {
                woken.push(due);
            }
        }
        let triggers = woken.len();
        let events = Arc::clone(self);
        tokio::spawn(async move {
            let mut summary = Summary::default();
            for due in &woken {
                events.poll(due, true, &mut summary).await;
            }
            tracing::info!(started = summary.started, errors = summary.errors, "a gbrain wake was handled");
        });
        Ok(WakeAccepted { accepted: true, brain_id: id, triggers })
    }
}

/// `gbrain.poll_events`: one look at the outbox for every `gbrain_events`
/// trigger whose `poll_interval_s` has passed.
pub struct PollEventsJob {
    events: Arc<BrainEvents>,
}

impl PollEventsJob {
    /// The job.
    pub fn new(events: Arc<BrainEvents>) -> Self {
        Self { events }
    }
}

#[async_trait]
impl MaintenanceJob for PollEventsJob {
    fn name(&self) -> &'static str {
        "gbrain.poll_events"
    }

    fn description(&self) -> &'static str {
        "Read gbrain's outbox and start a run for each new event of a gbrain_events trigger"
    }

    async fn run(&self, _: Object) -> Result<Value> {
        Ok(json!(self.events.poll_due().await?))
    }
}

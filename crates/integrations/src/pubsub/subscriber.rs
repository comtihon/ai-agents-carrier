//! Pulls the subscriptions of `pubsub` triggers and starts their runs.
//!
//! Consumers of one subscription compete for its messages, so triggers that
//! name the same subscription share one puller, which starts a run for each of
//! them. A trigger that names none gets a subscription of its own.
//!
//! A subscription outlives the process: messages published while carrier is
//! down wait in it. It is deleted only when this process created it and its
//! last trigger is gone, never on shutdown.
//!
//! A message is acknowledged once its runs are saved, not when they end. One
//! delivered twice starts no second run: runs are unique per workflow and
//! message.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::{
    full_topic, NoUsageLog, Repository, RunStarter, StartRun, UsageCount, UsageKey, UsageKind, UsageLog, UsageRecord,
};
use carrier_core::step::{Step, StepType};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_steps::triggers::{PubsubConfig, PUBSUB, TRIGGER_INFO, TRIGGER_PAYLOAD};
use chrono::Utc;
use futures::future::join_all;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::client::{Message, PubsubClient, Received};
use super::events::{check_payload, event_id_of, EventDefinition, Events};

/// Waits after failed pulls, doubling from the first to the last.
const BACKOFF: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(60));

/// `PUBSUB_*` settings of the deployment.
#[derive(Debug, Clone)]
pub struct SubscriberConfig {
    /// `PUBSUB_PROJECT_ID`: where short names are.
    pub project_id: Option<String>,
    /// `PUBSUB_SUBSCRIPTION_PREFIX` of the subscriptions carrier creates.
    pub subscription_prefix: String,
    /// `PUBSUB_ACK_DEADLINE_SECONDS` of the subscriptions carrier creates.
    pub ack_deadline: Duration,
    /// `PUBSUB_MAX_MESSAGES` handled at once per subscription.
    pub max_messages: u64,
    /// `PUBSUB_DROP_INVALID_MESSAGES`: acknowledge messages no trigger can use
    /// instead of having them delivered again.
    pub drop_invalid_messages: bool,
    /// `PUBSUB_DELETE_ORPHANED_SUBSCRIPTIONS`.
    pub delete_orphaned_subscriptions: bool,
}

impl Default for SubscriberConfig {
    fn default() -> Self {
        Self {
            project_id: None,
            subscription_prefix: "aac-".into(),
            ack_deadline: Duration::from_secs(60),
            max_messages: 10,
            drop_invalid_messages: true,
            delete_orphaned_subscriptions: true,
        }
    }
}

/// A trigger with everything its event and the deployment supply.
struct Trigger {
    workflow_id: String,
    step_id: String,
    config: PubsubConfig,
    /// As configured; part of a message's identity.
    topic: String,
    topic_path: String,
    subscription: String,
    project_id: String,
    schema: Option<Object>,
    ack_deadline: u64,
    max_messages: u64,
}

type Key = (String, String);

impl Trigger {
    fn key(&self) -> Key {
        (self.workflow_id.clone(), self.step_id.clone())
    }

    /// The event it listens to.
    fn event_id(&self) -> String {
        event_of(&self.config, &self.topic)
    }

    /// Start a run; whether one was. A workflow that is switched off starts
    /// none, nor does a message that started one before.
    async fn start(&self, starter: &dyn RunStarter, payload: &Value, message: &Message) -> Result<bool> {
        let now = Utc::now();
        let info = json!({
            "type": "pubsub", "topic": self.topic, "subscription": self.subscription,
            "message_id": message.message_id, "publish_time": message.publish_time,
            "attributes": message.attributes, "triggered_at": now.to_rfc3339(), "step_id": self.step_id,
        });
        let id = Some(&message.message_id).filter(|id| !id.is_empty());
        let request = StartRun {
            workflow_id: self.workflow_id.clone(),
            user_request: self.config.request(payload, now),
            state: Object::from_iter([(TRIGGER_PAYLOAD.to_owned(), payload.clone()), (TRIGGER_INFO.to_owned(), info)]),
            trigger_message_id: id.map(|id| format!("{}/{id}", self.topic)),
            ..StartRun::default()
        };
        let (workflow, message) = (&self.workflow_id, &message.message_id);
        match starter.start(request).await {
            Ok(run) => tracing::info!(run, workflow, message, "a Pub/Sub message started a run"),
            Err(error @ (Error::Conflict(_) | Error::NotFound(_))) => {
                tracing::info!(workflow, message, %error, "a Pub/Sub message started no run");
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
        Ok(true)
    }
}

/// The id of the event a trigger names, or of the one made of its topic.
fn event_of(config: &PubsubConfig, topic: &str) -> String {
    config.event().map_or_else(|| event_id_of(topic), str::to_owned)
}

/// The ids of the events that trigger `workflow`, each once.
pub fn events_of(workflow: &WorkflowDefinition) -> BTreeSet<String> {
    let steps = workflow.steps.iter().filter(|step| step.kind == PUBSUB.info().name);
    let configs = steps.filter_map(|step| PubsubConfig::of(step).ok());
    let named = configs.filter(|config| config.event().is_some() || config.topic.is_some());
    named.map(|config| event_of(&config, config.topic.as_deref().unwrap_or_default())).collect()
}

type Triggers = Arc<Mutex<BTreeMap<Key, Arc<Trigger>>>>;

fn snapshot(triggers: &Triggers) -> Vec<Arc<Trigger>> {
    triggers.lock().unwrap_or_else(PoisonError::into_inner).values().cloned().collect()
}

struct Stream {
    topic_path: String,
    /// By this process, so it may delete it.
    created: bool,
    triggers: Triggers,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

/// Keeps one puller per subscription. Only the serving process may run it.
pub struct Subscriber {
    client: PubsubClient,
    events: Events,
    workflows: Arc<dyn Repository<WorkflowDefinition>>,
    starter: Arc<dyn RunStarter>,
    config: SubscriberConfig,
    /// By full subscription path.
    streams: tokio::sync::Mutex<HashMap<String, Stream>>,
    usage: Arc<dyn UsageLog>,
}

impl Subscriber {
    /// Subscribes to nothing until [`Self::start`].
    pub fn new(
        client: PubsubClient,
        events: Events,
        workflows: Arc<dyn Repository<WorkflowDefinition>>,
        starter: Arc<dyn RunStarter>,
        config: SubscriberConfig,
    ) -> Self {
        let (streams, usage) = (tokio::sync::Mutex::default(), Arc::new(NoUsageLog));
        Self { client, events, workflows, starter, config, streams, usage }
    }

    /// Tell `usage` what arrives. Only before [`Self::start`].
    #[must_use]
    pub fn counted_by(self, usage: Arc<dyn UsageLog>) -> Self {
        Self { usage, ..self }
    }

    /// Subscribe the triggers of every workflow.
    pub async fn start(&self) -> Result<()> {
        for workflow in self.workflows.list().await? {
            self.sync(&workflow).await;
        }
        Ok(())
    }

    /// Stop pulling and wait until messages at hand are settled. Every
    /// subscription stays.
    pub async fn stop(&self) {
        let streams = std::mem::take(&mut *self.streams.lock().await);
        for stream in streams.values() {
            stream.stop.cancel();
        }
        join_all(streams.into_values().map(|stream| stream.task)).await;
    }

    /// Make the subscriptions of a workflow those of its saved definition.
    ///
    /// A trigger that cannot be used is logged and does not affect the others;
    /// one that worked before stays subscribed as it was, so an outage at
    /// Google cannot silence it. A disabled workflow stays subscribed: its
    /// messages are dropped, not kept for later.
    pub async fn sync(&self, workflow: &WorkflowDefinition) {
        let mut streams = self.streams.lock().await;
        let mut kept = Vec::new();
        for step in workflow.steps.iter().filter(|s| s.kind == PUBSUB.info().name) {
            let key = (workflow.id.clone(), step.id.clone());
            if let Err(error) = self.register(&mut streams, &workflow.id, step).await {
                tracing::error!(workflow = workflow.id, step = step.id, %error, "a Pub/Sub trigger is not usable");
            }
            kept.push(key);
        }
        self.release(&mut streams, |key, _| key.0 == workflow.id && !kept.contains(key)).await;
    }

    /// Release the subscriptions of a deleted workflow.
    pub async fn remove(&self, workflow_id: &str) {
        let mut streams = self.streams.lock().await;
        self.release(&mut streams, |key, _| key.0 == workflow_id).await;
    }

    /// `workflow:step` of the triggers on each subscription.
    pub async fn subscriptions(&self) -> BTreeMap<String, Vec<String>> {
        let streams = self.streams.lock().await;
        let names =
            |s: &Stream| snapshot(&s.triggers).iter().map(|t| format!("{}:{}", t.workflow_id, t.step_id)).collect();
        streams.iter().map(|(path, stream)| (path.clone(), names(stream))).collect()
    }

    async fn resolve(&self, workflow_id: &str, step: &Step) -> Result<Trigger> {
        let config = PubsubConfig::of(step)?;
        let event = match config.event() {
            Some(id) => self.events.resolve(id).await?,
            None => EventDefinition::default(),
        };
        let own = |value: &Option<String>, other: &str| value.clone().unwrap_or_else(|| other.trim().to_owned());
        let topic = own(&config.topic, &event.topic);
        if topic.is_empty() {
            return Err(Error::Invalid("no topic configured (set `topic`, or point `event` at an event)".into()));
        }
        let mut project_id = own(&config.project_id, &event.project_id);
        if project_id.is_empty() {
            project_id = self.config.project_id.clone().unwrap_or_default();
        }
        let topic_path = full_topic(&topic, Some(&project_id))?;
        let mut subscription = own(&config.subscription, &event.subscription);
        if subscription.is_empty() {
            subscription = format!("{}{workflow_id}-{}", self.config.subscription_prefix, step.id);
        }
        if !subscription.starts_with("projects/") {
            let project =
                if project_id.is_empty() { topic_path.split('/').nth(1).unwrap_or_default() } else { &project_id };
            subscription = format!("projects/{project}/subscriptions/{subscription}");
        }
        let schema = config.schema.as_ref().and_then(Value::as_object).cloned().filter(|s| !s.is_empty());
        Ok(Trigger {
            workflow_id: workflow_id.to_owned(),
            step_id: step.id.clone(),
            schema: schema.or(event.event_schema),
            ack_deadline: config.ack_deadline_seconds.unwrap_or(self.config.ack_deadline.as_secs()),
            max_messages: config.max_messages.unwrap_or(self.config.max_messages).max(1),
            config,
            topic,
            topic_path,
            subscription,
            project_id,
        })
    }

    async fn register(&self, streams: &mut HashMap<String, Stream>, workflow_id: &str, step: &Step) -> Result<()> {
        let trigger = Arc::new(self.resolve(workflow_id, step).await?);
        let path = trigger.subscription.clone();
        let mut created = false;
        if !streams.contains_key(&path) {
            created = self.client.ensure(&path, &trigger.topic_path, trigger.ack_deadline).await?;
            streams.insert(path.clone(), self.open(&trigger, created));
        }
        if let Some(stream) = streams.get(&path) {
            stream.triggers.lock().unwrap_or_else(PoisonError::into_inner).insert(trigger.key(), Arc::clone(&trigger));
            if stream.topic_path != trigger.topic_path {
                tracing::warn!(
                    workflow = workflow_id,
                    step = step.id,
                    subscription = path,
                    "this subscription belongs to {}, not to {}: messages come from the former",
                    stream.topic_path,
                    trigger.topic_path
                );
            }
        }
        // Where the step pointed before.
        let key = trigger.key();
        self.release(streams, |other, at| *other == key && at != path).await;
        tracing::info!(
            workflow = workflow_id,
            step = step.id,
            subscription = path,
            created,
            "Pub/Sub trigger subscribed"
        );
        if created {
            let event = EventDefinition {
                id: event_id_of(&trigger.topic),
                name: trigger.topic.clone(),
                description: Some("Created from a workflow Pub/Sub trigger".into()),
                topic: trigger.topic.clone(),
                subscription: path,
                project_id: trigger.project_id.clone(),
                event_schema: trigger.schema.clone(),
                ..EventDefinition::default()
            };
            if let Err(error) = self.events.note_subscription(trigger.config.event(), event).await {
                tracing::warn!(workflow = workflow_id, %error, "a new subscription could not be noted as an event");
            }
        }
        Ok(())
    }

    fn open(&self, first: &Arc<Trigger>, created: bool) -> Stream {
        let triggers = Triggers::new(Mutex::new(BTreeMap::from([(first.key(), Arc::clone(first))])));
        let stop = CancellationToken::new();
        let puller = Puller {
            client: self.client.clone(),
            starter: Arc::clone(&self.starter),
            subscription: first.subscription.clone(),
            triggers: Arc::clone(&triggers),
            drop_invalid: self.config.drop_invalid_messages,
            usage: Arc::clone(&self.usage),
        };
        let task = tokio::spawn(puller.run(stop.clone()));
        Stream { topic_path: first.topic_path.clone(), created, triggers, stop, task }
    }

    /// Drop the triggers `gone` picks by key and subscription, and close what
    /// has none left.
    async fn release(&self, streams: &mut HashMap<String, Stream>, gone: impl Fn(&Key, &str) -> bool) {
        let mut empty = Vec::new();
        for (path, stream) in streams.iter() {
            let mut triggers = stream.triggers.lock().unwrap_or_else(PoisonError::into_inner);
            triggers.retain(|key, _| !gone(key, path));
            if triggers.is_empty() {
                empty.push(path.clone());
            }
        }
        for path in empty {
            let Some(stream) = streams.remove(&path) else { continue };
            stream.stop.cancel();
            if stream.task.await.is_err() {
                tracing::error!(subscription = path, "a Pub/Sub puller crashed");
            }
            if stream.created && self.config.delete_orphaned_subscriptions {
                match self.client.remove(&path).await {
                    Ok(()) => tracing::info!(subscription = path, "a subscription without triggers was deleted"),
                    Err(error) => tracing::warn!(subscription = path, %error, "deleting a subscription failed"),
                }
            }
        }
    }
}

struct Puller {
    client: PubsubClient,
    starter: Arc<dyn RunStarter>,
    subscription: String,
    triggers: Triggers,
    drop_invalid: bool,
    usage: Arc<dyn UsageLog>,
}

impl Puller {
    async fn run(self, stop: CancellationToken) {
        let mut wait = BACKOFF.0;
        loop {
            let max = snapshot(&self.triggers).iter().map(|t| t.max_messages).max().unwrap_or(1);
            let pulled = tokio::select! {
                () = stop.cancelled() => return,
                pulled = self.client.pull(&self.subscription, max) => pulled,
            };
            let handled = match pulled {
                Ok(messages) => self.handle(messages).await,
                Err(error) => Err(error),
            };
            match handled {
                Ok(()) => wait = BACKOFF.0,
                Err(error) => {
                    tracing::warn!(subscription = self.subscription, %error, "pulling failed");
                    tokio::select! {
                        () = stop.cancelled() => return,
                        () = tokio::time::sleep(wait) => {}
                    }
                    wait = (wait * 2).min(BACKOFF.1);
                }
            }
        }
    }

    async fn handle(&self, messages: Vec<Received>) -> Result<()> {
        let verdicts = join_all(messages.iter().map(|m| self.deliver(&m.message))).await;
        let ids = |done: bool| -> Vec<String> {
            messages.iter().zip(&verdicts).filter(|(_, d)| **d == done).map(|(m, _)| m.ack_id.clone()).collect()
        };
        let settled = [
            self.client.settle(&self.subscription, &ids(true), true).await,
            self.client.settle(&self.subscription, &ids(false), false).await,
        ];
        settled.into_iter().collect::<Result<()>>()?;
        // Those come back at once; wait before asking for them.
        if verdicts.iter().any(|done| !done) && !verdicts.contains(&true) {
            return Err(Error::Unavailable("no message could be handled".into()));
        }
        Ok(())
    }

    /// Start the runs of one message; whether it is finished.
    async fn deliver(&self, message: &Message) -> bool {
        let triggers = snapshot(&self.triggers);
        if triggers.is_empty() {
            return false;
        }
        let payload = decode(&message.data);
        let (mut usable, mut failed) = (0, 0);
        let mut outcomes = Vec::new();
        for trigger in &triggers {
            let (workflow, step) = (&trigger.workflow_id, &trigger.step_id);
            if let Err(error) = trigger.schema.as_ref().map_or(Ok(()), |schema| check_payload(&payload, schema)) {
                tracing::warn!(workflow, step, message = message.message_id, %error, "a Pub/Sub message does not fit");
                continue;
            }
            usable += 1;
            match trigger.start(self.starter.as_ref(), &payload, message).await {
                Ok(started) => outcomes.push((trigger, if started { "started" } else { "none" })),
                Err(error) => {
                    failed += 1;
                    tracing::error!(
                        workflow, step, message = message.message_id, %error, "a Pub/Sub message started no run"
                    );
                }
            }
        }
        // One that comes back is counted when it is finished.
        if failed == 0 && (usable > 0 || self.drop_invalid) {
            self.count(&message.message_id, &triggers, &outcomes).await;
        }
        if usable == 0 {
            return self.drop_invalid;
        }
        // Delivered again it is harmless to those that started.
        failed == 0
    }
}

impl Puller {
    /// Count a message once for its event, and what each trigger made of it.
    async fn count(&self, message: &str, triggers: &[Arc<Trigger>], outcomes: &[(&Arc<Trigger>, &'static str)]) {
        let record = |event: String, workflow: Option<String>, outcome: &str| {
            let key = UsageKey {
                kind: UsageKind::Event,
                event_id: Some(event),
                workflow_id: workflow,
                outcome: Some(outcome.to_owned()),
                ..UsageKey::default()
            };
            UsageRecord::now(key, UsageCount::once())
        };
        for event in triggers.iter().map(|trigger| trigger.event_id()).collect::<BTreeSet<_>>() {
            let name = json!([event, message]).to_string();
            let arrived = record(event, None, "received");
            // Every trigger with a subscription of its own gets the message.
            self.usage.record(if message.is_empty() { arrived } else { arrived.once(name) }).await;
        }
        for (trigger, outcome) in outcomes {
            self.usage.record(record(trigger.event_id(), Some(trigger.workflow_id.clone()), outcome)).await;
        }
    }
}

/// The body as an object; anything else becomes `{"raw": …}`.
fn decode(data: &str) -> Value {
    let bytes = STANDARD.decode(data).unwrap_or_default();
    match serde_json::from_slice(&bytes) {
        Ok(object @ Value::Object(_)) => object,
        Ok(other) => json!({"raw": other}),
        Err(_) => json!({"raw": String::from_utf8_lossy(&bytes)}),
    }
}

//! Events: topics a workflow can be triggered by, with the schema of their
//! messages.

use std::sync::Arc;

use carrier_core::model::Document;
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// One topic that workflows subscribe to.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EventDefinition {
    /// What a trigger's `event` names.
    pub id: String,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// What it means.
    #[serde(default)]
    pub description: Option<String>,
    /// A short name or `projects/<p>/topics/<t>`.
    #[serde(default)]
    pub topic: String,
    /// Empty: one is created on first use and noted here.
    #[serde(default)]
    pub subscription: String,
    /// Empty: the deployment's project.
    #[serde(default)]
    pub project_id: String,
    /// Top-level type, required keys and property types of a message.
    #[serde(default)]
    pub event_schema: Option<Object>,
    /// Set on the first save.
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    /// Set on every save.
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

impl Document for EventDefinition {
    const COLLECTION: &'static str = "event_definitions";
    const KIND: &'static str = "event";
    fn id(&self) -> &str {
        &self.id
    }
}

/// An event from before events existed: a data source with `kind: pubsub`.
/// Read only.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LegacyEvent {
    /// The data source's id.
    pub id: String,
    /// `pubsub`, or some other kind of data source.
    pub kind: String,
    /// Topic, subscription, project and schema.
    pub pubsub: Option<Object>,
}

impl Document for LegacyEvent {
    const COLLECTION: &'static str = "data_source_definitions";
    const KIND: &'static str = "data source";
    fn id(&self) -> &str {
        &self.id
    }
}

impl LegacyEvent {
    fn into_event(self) -> Result<EventDefinition> {
        let fields = self.pubsub.filter(|_| self.kind == "pubsub");
        let mut fields = fields.ok_or_else(|| Error::Invalid(format!("'{}' is not an event", self.id)))?;
        fields.retain(|_, value| !value.is_null());
        fields.insert("id".into(), json!(self.id));
        serde_json::from_value(Value::Object(fields))
            .map_err(|e| Error::Invalid(format!("data source '{}' is not a usable event: {e}", self.id)))
    }
}

/// Body of `POST /events`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewEvent {
    /// The event's id.
    pub id: String,
    /// Everything else.
    #[serde(flatten)]
    pub fields: EventChanges,
}

/// Body of `PUT /events/{id}`: fields left out or null keep their value.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct EventChanges {
    /// Display name; unique.
    pub name: Option<String>,
    /// What it means.
    pub description: Option<String>,
    /// The topic.
    pub topic: Option<String>,
    /// The subscription to pull from.
    pub subscription: Option<String>,
    /// The project.
    pub project_id: Option<String>,
    /// The messages' schema.
    pub event_schema: Option<Object>,
}

impl EventChanges {
    fn apply(self, event: &mut EventDefinition) {
        let set = |field: &mut String, value: Option<String>| {
            if let Some(value) = value {
                *field = value;
            }
        };
        set(&mut event.name, self.name);
        set(&mut event.topic, self.topic);
        set(&mut event.subscription, self.subscription);
        set(&mut event.project_id, self.project_id);
        event.description = self.description.or(event.description.take());
        event.event_schema = self.event_schema.or(event.event_schema.take());
    }
}

/// An event without its schema, which dominates the size of a list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EventSummary {
    /// The event's id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// What it means.
    pub description: Option<String>,
    /// The topic.
    pub topic: String,
}

/// Answer of `GET /events`.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum EventList {
    /// `view=full`.
    Full(Vec<EventDefinition>),
    /// `view=summary`.
    Summary(Vec<EventSummary>),
}

/// The event definitions.
#[derive(Clone)]
pub struct Events {
    store: Arc<dyn Repository<EventDefinition>>,
    legacy: Arc<dyn Repository<LegacyEvent>>,
}

impl Events {
    /// `legacy` holds the data sources, some of which may be old events.
    pub fn new(store: Arc<dyn Repository<EventDefinition>>, legacy: Arc<dyn Repository<LegacyEvent>>) -> Self {
        Self { store, legacy }
    }

    /// `GET /events`.
    pub async fn list(&self, summary: bool) -> Result<EventList> {
        let events = self.store.list().await?;
        if !summary {
            return Ok(EventList::Full(events));
        }
        let short =
            |e: EventDefinition| EventSummary { id: e.id, name: e.name, description: e.description, topic: e.topic };
        Ok(EventList::Summary(events.into_iter().map(short).collect()))
    }

    /// `GET /events/{id}`.
    pub async fn get(&self, id: &str) -> Result<EventDefinition> {
        self.store.get(id).await?.ok_or_else(|| Error::NotFound(format!("Event '{id}' not found")))
    }

    /// `POST /events`. An id or name in use is refused: replacing an event that
    /// workflows subscribe to has to be asked for with an update.
    pub async fn create(&self, new: NewEvent) -> Result<EventDefinition> {
        if new.id.trim().is_empty() {
            return Err(Error::Invalid("An event needs an id".into()));
        }
        let taken = || Error::Conflict(format!("Event '{}' already exists", new.id));
        if self.store.get(&new.id).await?.is_some() {
            return Err(taken());
        }
        let mut event = EventDefinition { id: new.id.clone(), ..EventDefinition::default() };
        new.fields.clone().apply(&mut event);
        self.check(&event).await?;
        stamp(&mut event);
        self.store.insert(&event).await.map_err(|e| if matches!(e, Error::Conflict(_)) { taken() } else { e })?;
        Ok(event)
    }

    /// `PUT /events/{id}`.
    pub async fn update(&self, id: &str, changes: EventChanges) -> Result<EventDefinition> {
        let mut event = self.get(id).await?;
        changes.apply(&mut event);
        self.check(&event).await?;
        stamp(&mut event);
        self.store.put(&event).await?;
        Ok(event)
    }

    /// `DELETE /events/{id}`. Triggers that name it stop resolving.
    pub async fn delete(&self, id: &str) -> Result<()> {
        if self.store.delete(id).await? {
            return Ok(());
        }
        Err(Error::NotFound(format!("Event '{id}' not found")))
    }

    async fn check(&self, event: &EventDefinition) -> Result<()> {
        if event.topic.trim().is_empty() {
            return Err(Error::Invalid("An event needs a topic".into()));
        }
        if event.name.trim().is_empty() {
            return Ok(());
        }
        let same_name = self.store.find(Object::from_iter([("name".to_owned(), json!(event.name))])).await?;
        match same_name.iter().find(|other| other.id != event.id) {
            Some(other) => Err(Error::Conflict(format!("Event '{}' already exists (id '{}')", event.name, other.id))),
            None => Ok(()),
        }
    }

    /// The event a trigger names.
    pub(super) async fn resolve(&self, id: &str) -> Result<EventDefinition> {
        if let Some(event) = self.store.get(id).await? {
            return Ok(event);
        }
        match self.legacy.get(id).await? {
            Some(source) => source.into_event(),
            None => Err(Error::NotFound(format!("event '{id}' not found"))),
        }
    }

    /// Note a subscription that was just created, so that the next workflow
    /// finds it: on the event the trigger named, else on one for its topic.
    pub(super) async fn note_subscription(&self, named: Option<&str>, created: EventDefinition) -> Result<()> {
        let id = named.map_or_else(|| created.id.clone(), str::to_owned);
        let mut event = match (self.store.get(&id).await?, named) {
            (Some(event), _) if event.subscription == created.subscription => return Ok(()),
            (Some(event), _) => EventDefinition { subscription: created.subscription, ..event },
            (None, None) => created,
            (None, Some(_)) => return Ok(()),
        };
        stamp(&mut event);
        self.store.put(&event).await
    }
}

fn stamp(event: &mut EventDefinition) {
    let now = Utc::now();
    event.updated_at = Some(now);
    event.created_at.get_or_insert(now);
}

/// `pubsub-<topic>`: the id of the event made for a trigger that names only a
/// topic.
pub(super) fn event_id_of(topic: &str) -> String {
    let name = topic.rsplit('/').next().unwrap_or_default();
    let mut slug = String::new();
    for c in name.chars() {
        match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' => slug.push(c.to_ascii_lowercase()),
            _ if slug.ends_with('-') => {}
            _ => slug.push('-'),
        }
    }
    let slug = slug.trim_matches('-');
    format!("pubsub-{}", if slug.is_empty() { "topic" } else { slug })
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn has_type(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        "boolean" => value.is_boolean(),
        _ => true,
    }
}

/// Check top-level type, required keys and property types of a message, like
/// data sources check their responses. Nothing else of JSON Schema counts.
pub(super) fn check_payload(payload: &Value, schema: &Object) -> Result<()> {
    let refuse = |what: String| Err(Error::Invalid(format!("event payload {what}")));
    if let Some(expected) = schema.get("type").and_then(Value::as_str).filter(|t| !has_type(payload, t)) {
        return refuse(format!("is {}, expected {expected}", type_name(payload)));
    }
    let Value::Object(payload) = payload else { return Ok(()) };
    let required = schema.get("required").and_then(Value::as_array);
    if let Some(key) = required.into_iter().flatten().filter_map(Value::as_str).find(|k| !payload.contains_key(*k)) {
        return refuse(format!("is missing required key '{key}'"));
    }
    for (key, spec) in schema.get("properties").and_then(Value::as_object).into_iter().flatten() {
        let (Some(value), Some(expected)) = (payload.get(key), spec.get("type").and_then(Value::as_str)) else {
            continue;
        };
        if !value.is_null() && !has_type(value, expected) {
            return refuse(format!("key '{key}' is {}, expected {expected}", type_name(value)));
        }
    }
    Ok(())
}

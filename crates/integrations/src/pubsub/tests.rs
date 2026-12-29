use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::{PublishRequest, Publisher, Repository, UsageLog, UsageRecord};
use carrier_core::{json, Error, Value};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::events::{check_payload, event_id_of};
use super::*;
use crate::testing::{clients, object, workflow, FixedToken, MemoryRepo, Starter};

/// Pub/Sub with whatever subscriptions exist; pulls answer from a queue.
#[derive(Default)]
struct FakeState {
    subscriptions: Mutex<BTreeMap<String, Value>>,
    queued: Mutex<VecDeque<Value>>,
    acked: Mutex<Vec<String>>,
    nacked: Mutex<Vec<String>>,
    deleted: Mutex<Vec<String>>,
    pulled: Mutex<Vec<String>>,
    broken: Mutex<bool>,
}

impl FakeState {
    fn answer(&self, request: &Request) -> ResponseTemplate {
        assert_eq!(request.headers["authorization"], "Bearer adc-token");
        if *self.broken.lock().unwrap() {
            return ResponseTemplate::new(503).set_body_json(json!({"error": {"message": "try later"}}));
        }
        let path = request.url.path().trim_start_matches("/v1/").to_owned();
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let ok = ResponseTemplate::new(200);
        let (name, verb) = path.rsplit_once(':').unwrap_or((&path, ""));
        let mut subscriptions = self.subscriptions.lock().unwrap();
        let ids = || body["ackIds"].as_array().unwrap().iter().map(|id| id.as_str().unwrap().to_owned());
        match (request.method.as_str(), verb) {
            ("PUT", "") => {
                subscriptions.insert(name.into(), body.clone());
                ok.set_body_json(body)
            }
            (_, "") if !subscriptions.contains_key(name) => ResponseTemplate::new(404),
            ("DELETE", "") => {
                subscriptions.remove(name);
                self.deleted.lock().unwrap().push(name.into());
                ok.set_body_json(json!({}))
            }
            ("GET", "") => ok.set_body_json(json!({"name": name})),
            ("POST", "pull") => {
                self.pulled.lock().unwrap().push(name.into());
                match self.queued.lock().unwrap().pop_front() {
                    Some(message) => {
                        let received = json!({"ackId": message["messageId"], "message": message});
                        ok.set_body_json(json!({"receivedMessages": [received]}))
                    }
                    None => ok.set_body_json(json!({})).set_delay(Duration::from_millis(20)),
                }
            }
            ("POST", "acknowledge") => {
                self.acked.lock().unwrap().extend(ids());
                ok.set_body_json(json!({}))
            }
            ("POST", "modifyAckDeadline") => {
                assert_eq!(body["ackDeadlineSeconds"], 0);
                self.nacked.lock().unwrap().extend(ids());
                ok.set_body_json(json!({}))
            }
            ("POST", "publish") => ok.set_body_json(json!({"messageIds": ["77"], "echo": body})),
            other => panic!("unexpected call {other:?}"),
        }
    }
}

struct Setup {
    _server: MockServer,
    google: Arc<FakeState>,
    client: PubsubClient,
    events: Arc<MemoryRepo<EventDefinition>>,
    legacy: Arc<MemoryRepo<LegacyEvent>>,
    starter: Arc<Starter>,
    subscriber: Subscriber,
    usage: Arc<Recorded>,
}

#[derive(Default)]
struct Recorded(Mutex<Vec<UsageRecord>>);

#[async_trait::async_trait]
impl UsageLog for Recorded {
    async fn record(&self, usage: UsageRecord) {
        self.0.lock().unwrap().push(usage);
    }
}

const OWN: &str = "projects/proj/subscriptions/aac-wf-t";

impl Setup {
    async fn new(changes: impl FnOnce(&mut SubscriberConfig)) -> Self {
        // Not a pooled one (`MockServer::start`): the puller of the test that had it
        // before may still live for a moment, and would take a message.
        let server = MockServer::builder().start().await;
        let google = Arc::new(FakeState::default());
        let script = Arc::clone(&google);
        let respond = move |request: &Request| script.answer(request);
        Mock::given(wiremock::matchers::any()).respond_with(respond).mount(&server).await;
        let client = PubsubClient::new(clients().trusted, Arc::new(FixedToken), &server.uri());
        let (events, legacy) = (Arc::new(MemoryRepo::default()), Arc::new(MemoryRepo::default()));
        let starter = Arc::new(Starter::default());
        let mut config = SubscriberConfig { project_id: Some("proj".into()), ..SubscriberConfig::default() };
        changes(&mut config);
        let catalogue = Events::new(events.clone(), legacy.clone());
        let workflows = Arc::new(MemoryRepo::default());
        let subscriber = Subscriber::new(client.clone(), catalogue, workflows, starter.clone(), config);
        let usage = Arc::new(Recorded::default());
        let subscriber = subscriber.counted_by(usage.clone());
        Self { _server: server, google, client, events, legacy, starter, subscriber, usage }
    }

    fn send(&self, id: &str, body: &str) {
        let message = json!({
            "data": STANDARD.encode(body), "messageId": id, "publishTime": "2026-01-01T00:00:00Z",
            "attributes": {"origin": "shop"},
        });
        self.google.queued.lock().unwrap().push_back(message);
    }

    /// Send a message and wait for its verdict: acknowledged or not.
    async fn verdict(&self, id: &str, body: &str) -> bool {
        self.send(id, body);
        for _ in 0..200 {
            for (list, verdict) in [(&self.google.acked, true), (&self.google.nacked, false)] {
                if list.lock().unwrap().iter().any(|seen| seen == id) {
                    return verdict;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("message {id} was never settled");
    }

    async fn on(&self) -> Vec<(String, Vec<String>)> {
        self.subscriber.subscriptions().await.into_iter().collect()
    }

    fn started(&self) -> Vec<String> {
        self.starter.requests().into_iter().map(|r| r.workflow_id).collect()
    }
}

fn trigger(changes: Value) -> Value {
    let mut step = json!({"id": "t", "type": "pubsub"});
    step.as_object_mut().unwrap().extend(object(changes));
    step
}

fn named(id: &str, steps: Value) -> WorkflowDefinition {
    WorkflowDefinition { id: id.into(), ..workflow(steps) }
}

#[tokio::test]
async fn publishes_a_message() {
    let setup = Setup::new(|_| {}).await;
    let request = PublishRequest {
        topic: "projects/p/topics/t".into(),
        data: b"{\"a\":1}".to_vec(),
        attributes: BTreeMap::from([("k".into(), "v".into())]),
        timeout: Duration::from_secs(5),
    };
    assert_eq!(setup.client.publish(request.clone()).await.unwrap(), "77");
    let sent = &setup._server.received_requests().await.unwrap()[0];
    assert_eq!(sent.url.path(), "/v1/projects/p/topics/t:publish");
    let body: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(body, json!({"messages": [{"data": "eyJhIjoxfQ==", "attributes": {"k": "v"}}]}));
    *setup.google.broken.lock().unwrap() = true;
    let error = setup.client.publish(request).await.unwrap_err();
    assert!(error.is_transient() && error.to_string().ends_with("try later"), "{error}");
}

#[tokio::test]
async fn a_message_starts_a_run_and_is_acknowledged() {
    let setup = Setup::new(|_| {}).await;
    let schema = json!({"type": "object", "required": ["id"]});
    let step = trigger(json!({"topic": "orders", "schema": schema, "ack_deadline_seconds": 30}));
    setup.subscriber.sync(&workflow(json!([step]))).await;
    let created = json!({"topic": "projects/proj/topics/orders", "ackDeadlineSeconds": 30});
    assert_eq!(setup.google.subscriptions.lock().unwrap()[OWN], created);
    assert_eq!(setup.on().await, [(OWN.to_owned(), vec!["wf:t".to_owned()])]);

    assert!(setup.verdict("m-1", r#"{"id": 7}"#).await);
    let request = setup.starter.requests().remove(0);
    assert_eq!(request.trigger_message_id.as_deref(), Some("orders/m-1"));
    assert_eq!(request.user_request, r#"{"id":7}"#);
    assert_eq!(request.state["trigger_payload"], json!({"id": 7}));
    let mut info = object(request.state["trigger_info"].clone());
    assert!(info.remove("triggered_at").is_some());
    assert_eq!(
        Value::Object(info),
        json!({
            "type": "pubsub", "topic": "orders", "subscription": OWN, "message_id": "m-1",
            "publish_time": "2026-01-01T00:00:00Z", "attributes": {"origin": "shop"}, "step_id": "t",
        })
    );

    // Delivered twice, does not fit, not JSON: no further run, not again.
    setup.google.acked.lock().unwrap().clear();
    for (id, body) in [("m-1", r#"{"id": 7}"#), ("m-2", "{}"), ("m-3", "plain text")] {
        assert!(setup.verdict(id, body).await, "{id}");
    }
    assert_eq!(setup.started().len(), 1);

    let event = setup.events.get("pubsub-orders").await.unwrap().unwrap();
    assert_eq!((event.topic.as_str(), event.subscription.as_str()), ("orders", OWN));
    assert_eq!(event.event_schema.map(Value::Object), Some(schema));
    assert_eq!(event.description.as_deref(), Some("Created from a workflow Pub/Sub trigger"));
    setup.subscriber.stop().await;
    assert!(setup.on().await.is_empty() && setup.google.deleted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn what_is_not_an_object_arrives_as_raw() {
    let setup = Setup::new(|_| {}).await;
    setup.subscriber.sync(&workflow(json!([trigger(json!({"topic": "orders"}))]))).await;
    setup.verdict("m-1", "plain text").await;
    setup.verdict("m-2", "[1]").await;
    let payloads: Vec<_> = setup.starter.requests().iter().map(|r| r.state["trigger_payload"].clone()).collect();
    assert_eq!(payloads, [json!({"raw": "plain text"}), json!({"raw": [1]})]);
}

#[tokio::test]
async fn messages_come_again_when_no_run_could_be_saved_or_when_told_to() {
    let setup = Setup::new(|config| config.drop_invalid_messages = false).await;
    let step = trigger(json!({"topic": "orders", "schema": {"required": ["id"]}}));
    setup.subscriber.sync(&workflow(json!([step]))).await;
    *setup.starter.refuse.lock().unwrap() = Some(Error::Unavailable("database down".into()));
    assert!(!setup.verdict("m-1", r#"{"id": 1}"#).await);

    let setup = Setup::new(|config| config.drop_invalid_messages = false).await;
    let step = trigger(json!({"topic": "orders", "schema": {"required": ["id"]}}));
    setup.subscriber.sync(&workflow(json!([step]))).await;
    assert!(!setup.verdict("m-1", "{}").await);

    // A workflow that is switched off or gone wants no messages.
    for error in [Error::Conflict("disabled".into()), Error::NotFound("gone".into())] {
        let setup = Setup::new(|_| {}).await;
        setup.subscriber.sync(&workflow(json!([trigger(json!({"topic": "orders"}))]))).await;
        *setup.starter.refuse.lock().unwrap() = Some(error);
        assert!(setup.verdict("m-1", "{}").await);
    }
}

#[tokio::test]
async fn triggers_of_one_subscription_share_its_messages() {
    let setup = Setup::new(|_| {}).await;
    let shared = "projects/proj/subscriptions/shared";
    setup.google.subscriptions.lock().unwrap().insert(shared.into(), json!({}));
    for (id, required) in [("wf-a", "a"), ("wf-b", "b")] {
        let step = trigger(json!({"topic": "orders", "subscription": "shared", "schema": {"required": [required]}}));
        setup.subscriber.sync(&named(id, json!([step]))).await;
    }
    assert_eq!(setup.on().await, [(shared.to_owned(), vec!["wf-a:t".to_owned(), "wf-b:t".to_owned()])]);
    setup.verdict("m-1", r#"{"a": 1, "b": 1}"#).await;
    setup.verdict("m-2", r#"{"b": 1}"#).await;
    assert_eq!(setup.started(), ["wf-a", "wf-b", "wf-b"]);
    assert!(setup.events.0.lock().unwrap().is_empty(), "an existing subscription is not noted");

    setup.subscriber.remove("wf-a").await;
    assert_eq!(setup.on().await[0].1, ["wf-b:t"]);
    setup.subscriber.remove("wf-b").await;
    assert!(setup.on().await.is_empty());
    assert!(setup.google.deleted.lock().unwrap().is_empty(), "not carrier's to delete");
}

#[tokio::test]
async fn what_arrives_is_counted_with_what_it_starts() {
    let setup = Setup::new(|_| {}).await;
    let shared = "projects/proj/subscriptions/shared";
    setup.google.subscriptions.lock().unwrap().insert(shared.into(), json!({}));
    for (id, required) in [("wf-a", "a"), ("wf-b", "b")] {
        let step = trigger(json!({"topic": "orders", "subscription": "shared", "schema": {"required": [required]}}));
        let workflow = named(id, json!([step]));
        assert_eq!(events_of(&workflow).into_iter().collect::<Vec<_>>(), ["pubsub-orders"]);
        setup.subscriber.sync(&workflow).await;
    }
    assert!(setup.verdict("m-1", r#"{"a": 1}"#).await);
    *setup.starter.refuse.lock().unwrap() = Some(Error::Conflict("disabled".into()));
    assert!(setup.verdict("m-2", r#"{"b": 1}"#).await);
    let records = std::mem::take(&mut *setup.usage.0.lock().unwrap());
    let text = |id: &Option<String>| id.clone().unwrap_or_default();
    let seen: Vec<_> = records.iter().map(|r| (text(&r.key.workflow_id), text(&r.key.outcome))).collect();
    let expected = [("", "received"), ("wf-a", "started"), ("", "received"), ("wf-b", "none")];
    assert_eq!(seen, expected.map(|(workflow, outcome)| (workflow.to_owned(), outcome.to_owned())));
    assert!(records.iter().all(|r| r.key.event_id.as_deref() == Some("pubsub-orders")));
    // The same message on another subscription is counted once by its name.
    assert_eq!(records[0].once.as_deref(), Some(r#"["pubsub-orders","m-1"]"#));

    // One that comes back is not counted yet.
    *setup.starter.refuse.lock().unwrap() = Some(Error::Unavailable("database down".into()));
    assert!(!setup.verdict("m-3", r#"{"b": 1}"#).await);
    assert!(setup.usage.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn subscriptions_follow_the_saved_workflow() {
    let setup = Setup::new(|_| {}).await;
    let step = |id: &str, topic: &str| json!({"id": id, "type": "pubsub", "topic": topic});
    setup.subscriber.sync(&workflow(json!([step("t", "orders"), step("u", "refunds")]))).await;
    assert_eq!(setup.on().await.len(), 2);

    // Google is down: what worked stays.
    *setup.google.broken.lock().unwrap() = true;
    let moved = json!({"id": "t", "type": "pubsub", "topic": "orders", "subscription": "other"});
    setup.subscriber.sync(&workflow(json!([moved.clone(), step("u", "refunds")]))).await;
    assert_eq!(setup.on().await.len(), 2);
    assert_eq!(setup.on().await[0].0, OWN);
    *setup.google.broken.lock().unwrap() = false;

    setup.subscriber.sync(&workflow(json!([moved]))).await;
    let other = "projects/proj/subscriptions/other";
    assert_eq!(setup.on().await, [(other.to_owned(), vec!["wf:t".to_owned()])]);
    let mut deleted = setup.google.deleted.lock().unwrap().clone();
    deleted.sort();
    assert_eq!(deleted, [OWN, "projects/proj/subscriptions/aac-wf-u"]);

    let keep = Setup::new(|config| config.delete_orphaned_subscriptions = false).await;
    keep.subscriber.sync(&workflow(json!([step("t", "orders")]))).await;
    keep.subscriber.remove("wf").await;
    assert!(keep.on().await.is_empty() && keep.google.deleted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_trigger_takes_what_it_lacks_from_its_event() {
    let setup = Setup::new(|_| {}).await;
    let event = json!({"id": "orders", "topic": "projects/x/topics/orders", "project_id": "x"});
    setup.events.put(&serde_json::from_value(event).unwrap()).await.unwrap();
    let old = |id: &str, kind: &str| {
        json!({"id": id, "kind": kind, "name": "Old", "base_url": "", "pubsub": {
            "topic": "old", "subscription": "projects/p/subscriptions/kept", "project_id": "p", "event_schema": null}})
    };
    for source in [old("legacy", "pubsub"), old("api", "http")] {
        setup.legacy.put(&serde_json::from_value(source).unwrap()).await.unwrap();
    }
    let step = |id: &str, extra: Value| {
        let mut step = trigger(extra);
        step["id"] = json!(id);
        step
    };
    let steps = json!([
        step("bad", json!({"event": "missing"})),
        step("api", json!({"event": "api"})),
        step("none", json!({})),
        step("a", json!({"event": "orders"})),
        step("b", json!({"datasource": "legacy"})),
        step("c", json!({"event": "orders", "topic": "refunds", "subscription": "mine", "project_id": "y"})),
    ]);
    setup.subscriber.sync(&workflow(steps)).await;
    let subscriptions: Vec<_> = setup.on().await.into_iter().map(|(path, _)| path).collect();
    let own = "projects/x/subscriptions/aac-wf-a";
    assert_eq!(subscriptions, ["projects/p/subscriptions/kept", own, "projects/y/subscriptions/mine"]);
    assert_eq!(setup.events.0.lock().unwrap().len(), 1, "noted on the event it came from");
    let topic = |path: &str| setup.google.subscriptions.lock().unwrap()[path]["topic"].clone();
    assert_eq!(topic("projects/y/subscriptions/mine"), "projects/y/topics/refunds");
}

#[tokio::test]
async fn events_are_managed() {
    let setup = Setup::new(|_| {}).await;
    let events = Events::new(setup.events.clone(), setup.legacy.clone());
    let new = |value: Value| serde_json::from_value::<NewEvent>(value).unwrap();
    let error = events.create(new(json!({"id": "a", "topic": " "}))).await.unwrap_err();
    assert_eq!(error, Error::Invalid("An event needs a topic".into()));
    let created = events
        .create(new(json!({"id": "a", "name": "Orders", "topic": "orders", "event_schema": {"type": "object"}})))
        .await
        .unwrap();
    let mut view = json!(created);
    assert!(view["created_at"].is_string() && view["created_at"] == view["updated_at"]);
    for field in ["created_at", "updated_at"] {
        view.as_object_mut().unwrap().remove(field);
    }
    assert_eq!(
        view,
        json!({
            "id": "a", "name": "Orders", "description": null, "topic": "orders", "subscription": "", "project_id": "",
            "event_schema": {"type": "object"},
        })
    );
    for (body, message) in [
        (json!({"id": "a", "topic": "x"}), "Event 'a' already exists"),
        (json!({"id": "b", "name": "Orders", "topic": "x"}), "Event 'Orders' already exists (id 'a')"),
    ] {
        assert_eq!(events.create(new(body)).await.unwrap_err(), Error::Conflict(message.into()));
    }
    let changes = serde_json::from_value(json!({"description": "All orders", "topic": null})).unwrap();
    let updated = events.update("a", changes).await.unwrap();
    assert_eq!((updated.topic.as_str(), updated.created_at), ("orders", created.created_at));
    let summary = json!(events.list(true).await.unwrap());
    assert_eq!(summary, json!([{"id": "a", "name": "Orders", "description": "All orders", "topic": "orders"}]));
    assert!(json!(events.list(false).await.unwrap())[0].get("event_schema").is_some());
    events.delete("a").await.unwrap();
    assert_eq!(events.delete("a").await.unwrap_err(), Error::NotFound("Event 'a' not found".into()));
    assert!(matches!(events.get("a").await, Err(Error::NotFound(_))));
}

#[test]
fn payloads_are_checked_against_the_schema() {
    let schema = json!({"type": "object", "required": ["id"], "properties": {
        "id": {"type": "integer"}, "tags": {"type": "array"}, "odd": "ignored"}});
    let check = |payload: Value| check_payload(&payload, &object(schema.clone()));
    assert!(check(json!({"id": 1, "tags": null, "odd": 1, "more": {}})).is_ok());
    for (payload, why) in [
        (json!([]), "is an array, expected object"),
        (json!({}), "is missing required key 'id'"),
        (json!({"id": "1"}), "key 'id' is a string, expected integer"),
    ] {
        assert_eq!(check(payload).unwrap_err(), Error::Invalid(format!("event payload {why}")));
    }
    assert!(check_payload(&json!([1]), &object(json!({}))).is_ok());
}

#[test]
fn events_are_named_after_their_topic() {
    for (topic, id) in
        [("orders", "pubsub-orders"), ("projects/p/topics/Shop.Orders", "pubsub-shop-orders"), ("...", "pubsub-topic")]
    {
        assert_eq!(event_id_of(topic), id);
    }
}

//! Pub/Sub, from the message to the run.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::{json, Result, Value};
use carrier_net::gcp::{AccessTokens, AdcConfig, GcpClient};
use carrier_server::app::{Foundation, Google};
use carrier_server::plugins::integrations::Endpoints;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::{api, gated, plugins, save, stored_runs};
use crate::support::Api;

struct Token;

#[async_trait]
impl AccessTokens for Token {
    async fn token(&self, _: &[&str]) -> Result<String> {
        Ok("ya29.unit-test".into())
    }
}

/// Subscriptions, one message to pull, and what was acknowledged.
#[derive(Default)]
struct PubSub {
    subscriptions: Mutex<BTreeSet<String>>,
    queued: Mutex<Vec<Value>>,
    acknowledged: Mutex<Vec<Value>>,
}

impl PubSub {
    fn answer(&self, request: &Request) -> ResponseTemplate {
        let (path, ok) = (request.url.path().to_owned(), ResponseTemplate::new(200));
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let (name, verb) = path.rsplit_once(':').unwrap_or((&path, ""));
        let mut subscriptions = self.subscriptions.lock().unwrap();
        match (request.method.as_str(), verb) {
            ("PUT", _) => {
                subscriptions.insert(name.into());
                ok.set_body_json(body)
            }
            ("DELETE", _) => {
                subscriptions.remove(name);
                ok.set_body_json(json!({}))
            }
            (_, "") if !subscriptions.contains(name) => ResponseTemplate::new(404),
            (_, "pull") => {
                let messages: Vec<Value> = self.queued.lock().unwrap().drain(..).collect();
                ok.set_body_json(json!({ "receivedMessages": messages })).set_delay(Duration::from_millis(10))
            }
            (_, "acknowledge") => {
                self.acknowledged.lock().unwrap().push(body["ackIds"].clone());
                ok.set_body_json(json!({}))
            }
            _ => ok.set_body_json(json!({ "name": name })),
        }
    }
}

async fn eventually(what: &str, happened: impl Fn() -> bool) {
    for _ in 0..1000 {
        if happened() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("{what} never happened");
}

#[tokio::test]
async fn a_message_starts_a_run_of_a_workflow_saved_while_serving() {
    let (server, google) = (MockServer::start().await, Arc::new(PubSub::default()));
    let script = Arc::clone(&google);
    Mock::given(any()).respond_with(move |request: &Request| script.answer(request)).mount(&server).await;
    let mut foundation = Foundation::memory(&[("PUBSUB_ENABLED", "true"), ("PUBSUB_PROJECT_ID", "proj")]).unwrap();
    foundation.google = Some(Google {
        tokens: Arc::new(Token),
        client: GcpClient::new(foundation.trusted.clone(), Arc::new(Token)),
        adc: AdcConfig::from_lookup(|_| None),
    });
    let endpoints = Endpoints { pubsub: server.uri(), ..Endpoints::default() };
    let api = Api::from(foundation, plugins(endpoints)).await;
    save(&api, gated("orders", Some(json!({ "id": "t", "type": "pubsub", "topic": "orders" })))).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    // Only the process that serves subscribes.
    assert!(server.received_requests().await.unwrap().is_empty());

    let services = Arc::clone(&api.app.services);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/v1", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    let served = tokio::spawn(api.app.serve(listener, stop.clone().cancelled_owned()));
    let count = || google.subscriptions.lock().unwrap().len();
    eventually("the first subscription", || count() == 1).await;

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let late = gated("late", Some(json!({ "id": "t", "type": "pubsub", "topic": "late" })));
    assert_eq!(http.post(format!("{url}/workflows")).json(&late).send().await.unwrap().status().as_u16(), 201);
    eventually("the subscription of the new workflow", || count() == 2).await;
    assert_eq!(http.delete(format!("{url}/workflows/late")).send().await.unwrap().status().as_u16(), 204);
    eventually("the end of its subscription", || count() == 1).await;

    let message = json!({ "messageId": "m1", "data": STANDARD.encode(r#"{"order": 7}"#), "attributes": {} });
    google.queued.lock().unwrap().push(json!({ "ackId": "a1", "message": message }));
    eventually("the acknowledgement", || !google.acknowledged.lock().unwrap().is_empty()).await;
    let runs = stored_runs(&*services.run_store, "orders").await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["state"]["trigger_payload"]["order"], 7, "{runs:?}");

    stop.cancel();
    tokio::time::timeout(Duration::from_secs(20), served).await.unwrap().unwrap().unwrap();
    assert_eq!(count(), 1, "the subscription must outlive the process");
}

#[tokio::test]
async fn events_are_kept_by_id() {
    let api = api(&[]).await;
    let created = api
        .post("/api/v1/events", json!({ "id": "placed", "name": "Order placed", "topic": "orders" }))
        .await
        .expect(201);
    assert_eq!(created["id"], "placed");
    let path = "/api/v1/events/placed";
    let changed = api.call("PUT", path, Some(&json!({ "description": "From the shop" }))).await.expect(200);
    assert_eq!((&changed["name"], &changed["description"]), (&json!("Order placed"), &json!("From the shop")));
    assert_eq!(api.get("/api/v1/events?view=summary").await.expect(200).as_array().unwrap().len(), 1);
    api.get("/api/v1/events?view=nonsense").await.expect(422);
    assert_eq!(api.call("DELETE", path, None).await.status.as_u16(), 204);
    api.get(path).await.expect(404);
}

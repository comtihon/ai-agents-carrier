use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::WorkflowDefinition;
use carrier_core::{json, Error, Value};
use carrier_graph::{NodeContext, NodeOutcome};
use carrier_steps::Effects;

use super::trigger::{Filter, Issue};
use super::*;
use crate::shared::secrets::SecretInput;
use crate::shared::settings::IntegrationDoc;
use crate::shared::signature::sign;
use crate::testing::{build, clients, context, done, fatal, run, vault, workflow, Api, MemoryKv, MemoryRepo, Starter};

const TOKEN: &str = "sntrys_token";
const SECRET: &str = "client-secret";
const ISSUE: &str = "/api/0/organizations/acme/issues/4711/";

struct Fixture {
    api: Api,
    store: Arc<MemoryRepo<IntegrationDoc>>,
    sentry: Arc<Sentry>,
    effects: Effects,
}

impl Fixture {
    async fn new(deployment: impl FnOnce(&Api) -> SentryDeployment) -> Self {
        let api = Api::start().await;
        api.on("GET /api/0/organizations/acme/", 200, json!({"slug": "acme"}));
        let store = Arc::new(MemoryRepo::default());
        let deps = SentryDeps { settings: Some(store.clone()), vault: vault(&[]), clients: clients() };
        let sentry = Arc::new(Sentry::new(deployment(&api), deps));
        Self { api, store, sentry, effects: Effects::new(Arc::new(MemoryKv::default())) }
    }

    async fn configured() -> Self {
        let fixture = Self::new(|_| SentryDeployment::default()).await;
        fixture.sentry.save(&fixture.settings(), Some("admin")).await.unwrap();
        fixture
    }

    fn settings(&self) -> SentrySettingsRequest {
        SentrySettingsRequest {
            url: Some(self.api.url()),
            org: Some("acme".into()),
            auth_token: Some(SecretInput::typed(TOKEN)),
            client_secret: Some(SecretInput::typed(SECRET)),
        }
    }

    fn doc(&self) -> Option<IntegrationDoc> {
        self.store.0.lock().unwrap().get("sentry").cloned()
    }

    async fn error(&self, request: SentrySettingsRequest) -> String {
        self.sentry.save(&request, None).await.unwrap_err().to_string()
    }

    async fn step(&self, step: Value, state: Value) -> Result<NodeOutcome, carrier_graph::NodeError> {
        let mut step = step;
        step["id"] = json!("s");
        step["type"] = json!("sentry");
        let node = build(&SentryStep::new(self.sentry.clone(), self.effects.clone()), step, json!([])).unwrap();
        run(&node, state).await
    }
}

fn deployed(api: &Api) -> SentryDeployment {
    SentryDeployment {
        url: api.url(),
        org: "acme".into(),
        auth_token: TOKEN.into(),
        client_secret: SECRET.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn typed_secrets_are_stored_encrypted_and_never_shown() {
    let f = Fixture::configured().await;
    let stored = json!(f.doc().unwrap()).to_string();
    let view = json!(f.sentry.describe("https://carrier/hook").await.unwrap());
    for text in [stored, view.to_string()] {
        assert!(!text.contains(TOKEN) && !text.contains(SECRET), "{text}");
    }
    for (field, value) in [
        ("auth_token", json!("encrypted")),
        ("client_secret", json!("encrypted")),
        ("source", json!("ui")),
        ("configured", json!(true)),
        ("status", json!("ok")),
        ("detail", Value::Null),
        ("webhook_url", json!("https://carrier/hook")),
        ("updated_by", json!("admin")),
    ] {
        assert_eq!(view[field], value, "{field}");
    }
    assert_eq!(f.api.requests().await[0].headers["authorization"], format!("Bearer {TOKEN}"));
}

#[tokio::test]
async fn secrets_are_bound_to_field_and_host() {
    let f = Fixture::configured().await;
    let moved = SentrySettingsRequest { url: Some("https://evil.example".into()), ..Default::default() };
    assert!(f.error(moved).await.contains("re-enter"));
    let mut doc = f.doc().unwrap();
    let (token, secret) = (doc.fields["auth_token"].clone(), doc.fields["client_secret"].clone());
    doc.fields.insert("auth_token".into(), secret);
    doc.fields.insert("client_secret".into(), token);
    f.store.0.lock().unwrap().insert("sentry".into(), doc);
    let fresh = SentryDeps { settings: Some(f.store.clone()), vault: vault(&[]), clients: clients() };
    // A broken override does not fall back to the deployment's settings.
    let sentry = Sentry::new(deployed(&f.api), fresh);
    assert_eq!(json!(sentry.status().await)["status"], "unavailable");
    assert!(!sentry.verify_signature(b"{}", Some(&sign(SECRET, b"{}"))).await);
}

#[tokio::test]
async fn an_override_wins_and_deleting_it_reverts() {
    let f = Fixture::new(deployed).await;
    let view = json!(f.sentry.describe("u").await.unwrap());
    assert_eq!(
        (&view["source"], &view["auth_token"], &view["org"]),
        (&json!("env"), &json!("deployment"), &json!("acme"))
    );
    let typed = |text: &str| Some(SecretInput::typed(text));
    let org = |org: &str| SentrySettingsRequest { org: Some(org.into()), ..Default::default() };
    assert!(f.error(org("other")).await.contains("auth token"));
    assert!(f.error(SentrySettingsRequest { auth_token: typed("x"), ..org("other") }).await.contains("client secret"));
    assert!(f.error(org("Not A Slug!")).await.contains("slug"));
    assert!(f.doc().is_none());
    // Clearing a secret is a choice, not a copy.
    let request = SentrySettingsRequest { auth_token: typed("x"), client_secret: typed(""), ..Default::default() };
    f.sentry.save(&request, None).await.unwrap();
    assert!(!f.doc().unwrap().fields.contains_key("client_secret"));
    assert!(json!(f.sentry.status().await)["detail"].as_str().unwrap().contains("no client secret"));
    f.sentry.save(&org("third"), None).await.unwrap();
    let client = f.sentry.client().await.unwrap();
    assert_eq!((client.organization.as_str(), client.token.as_str(), client.base_url), ("third", "x", f.api.url()));
    f.sentry.delete().await.unwrap();
    assert_eq!(f.sentry.client().await.unwrap().token, TOKEN);
}

#[tokio::test]
async fn signatures_and_status() {
    let f = Fixture::configured().await;
    let body = br#"{"action":"created"}"#;
    let good = sign(SECRET, body);
    assert!(f.sentry.verify_signature(body, Some(&good)).await);
    for (body, header) in [(&body[..], Some("0".repeat(64))), (b"{}", Some(good)), (body, None)] {
        assert!(!f.sentry.verify_signature(body, header.as_deref()).await);
    }
    let blank = Fixture::new(|_| SentryDeployment::default()).await;
    assert_eq!(json!(blank.sentry.status().await), json!({"status": "not_configured", "detail": null}));
    assert!(!blank.sentry.verify_signature(b"", Some(&sign("", b""))).await);
    for (status, detail) in [(401, "rejected"), (404, "not found"), (500, "500")] {
        let f = Fixture::new(deployed).await;
        f.api.on("GET /api/0/organizations/acme/", status, json!({}));
        let view = json!(f.sentry.status().await);
        assert!(view["status"] == "unavailable" && view["detail"].as_str().unwrap().contains(detail), "{view}");
    }
}

fn payload(action: &str, id: &str) -> Value {
    json!({"action": action, "data": {"issue": {
        "id": id, "shortId": "BACKEND-1A", "title": "ZeroDivisionError", "level": "error", "userCount": 3,
        "project": {"id": "9", "slug": "backend"}, "permalink": "https://acme.sentry.io/issues/4711/",
    }}})
}

#[test]
fn deliveries_about_issues() {
    let issue = json!(Issue::read("issue", &payload("created", "4711")).unwrap());
    assert_eq!(
        issue,
        json!({
            "resource": "issue", "action": "created", "issue_id": "4711", "short_id": "BACKEND-1A",
            "title": "ZeroDivisionError", "culprit": "", "level": "error", "status": "", "platform": "",
            "project": "backend", "project_id": "9", "permalink": "https://acme.sentry.io/issues/4711/",
            "count": "", "user_count": 3, "first_seen": "", "last_seen": "", "environment": "", "event_id": "",
            "triggered_rule": "",
        })
    );
    let alert = json!({"action": "triggered", "data": {"triggered_rule": "High volume", "event": {
        "issue_id": 77, "title": "boom", "level": "fatal", "project": 9, "environment": "prod"}}});
    let alert = Issue::read("event_alert", &alert).unwrap();
    assert_eq!((alert.issue_id.as_str(), alert.project_id.as_str()), ("77", "9"));
    assert_eq!((alert.environment.as_str(), alert.triggered_rule.as_str()), ("prod", "High volume"));
    for (resource, payload) in
        [("installation", json!({"action": "created"})), ("issue", json!({"data": {}})), ("issue", json!([]))]
    {
        assert_eq!(Issue::read(resource, &payload), None);
    }
}

#[test]
fn filters() {
    for (filter, action, expected) in [
        (json!({}), "created", true),
        (json!({}), "resolved", false),
        (json!({"actions": ["unresolved"]}), "created", false),
        (json!({"actions": ["ignored"]}), "archived", true),
        (json!({"projects": ["frontend", "Backend"]}), "created", true),
        (json!({"projects": "9"}), "created", true),
        (json!({"projects": ["frontend"]}), "created", false),
        (json!({"levels": "error, fatal"}), "created", true),
        (json!({"levels": ["fatal"]}), "created", false),
    ] {
        let issue = Issue::read("issue", &payload(action, "1")).unwrap();
        let parsed: Filter = serde_json::from_value(filter.clone()).unwrap();
        assert_eq!(parsed.matches(&issue), expected, "{filter} {action}");
    }
}

fn dispatcher(trigger: Value) -> (SentryDispatcher, Arc<Starter>) {
    let workflows = Arc::new(MemoryRepo::<WorkflowDefinition>::default());
    let wf = workflow(json!([trigger, {"id": "fix", "type": "llm"}]));
    workflows.0.lock().unwrap().insert(wf.id.clone(), wf);
    let starter = Arc::new(Starter::default());
    let kv = Arc::new(MemoryKv::default());
    (SentryDispatcher::new(workflows, starter.clone(), kv, Duration::from_secs(86400)), starter)
}

fn counts(runs: u32, duplicates: u32, unmatched: u32) -> Dispatched {
    Dispatched { runs, duplicates, unmatched }
}

#[tokio::test(start_paused = true)]
async fn one_run_per_issue_and_window() {
    let trigger = json!({"id": "t", "type": "sentry_trigger", "actions": ["created", "unresolved"]});
    let (dispatcher, starter) = dispatcher(trigger);
    let send = |action: &'static str, id: &'static str| {
        let dispatcher = &dispatcher;
        async move { dispatcher.dispatch("issue", &payload(action, id), Some(&format!("{action}-{id}"))).await.unwrap() }
    };
    *starter.refuse.lock().unwrap() = Some(Error::Unavailable("db down".into()));
    assert_eq!(send("created", "1").await, counts(0, 0, 0));
    *starter.refuse.lock().unwrap() = None;
    assert_eq!(send("created", "1").await, counts(1, 0, 0));
    assert_eq!(send("unresolved", "1").await, counts(0, 1, 0));
    assert_eq!(send("created", "2").await, counts(1, 0, 0));
    assert_eq!(send("resolved", "3").await, counts(0, 0, 1));
    tokio::time::advance(Duration::from_secs(86401)).await;
    assert_eq!(send("unresolved", "1").await, counts(1, 0, 0));
    let first = &starter.requests()[0];
    assert_eq!(first.user_request, "Sentry created BACKEND-1A: ZeroDivisionError");
    assert_eq!(first.trigger_message_id.as_deref(), Some("sentry/created-1"));
    assert_eq!(first.state["trigger_payload"]["issue_id"], "1");
    assert_eq!(
        first.state["trigger_info"],
        json!({
        "source": "sentry", "resource": "issue", "action": "created", "request_id": "created-1", "step_id": "t"})
    );
}

#[tokio::test]
async fn window_zero_disables_deduplication() {
    let (dispatcher, _) = dispatcher(json!({"id": "t", "type": "sentry_trigger", "dedup_window_seconds": 0}));
    for _ in 0..2 {
        assert_eq!(dispatcher.dispatch("issue", &payload("created", "1"), None).await.unwrap(), counts(1, 0, 0));
    }
    assert_eq!(dispatcher.dispatch("installation", &json!({}), None).await.unwrap(), counts(0, 0, 0));
}

#[tokio::test]
async fn operations() {
    let f = Fixture::configured().await;
    f.api.on(&format!("GET {ISSUE}"), 200, json!({"id": "4711"}));
    f.api.on(&format!("GET {ISSUE}events/latest/"), 200, json!({"eventID": "e1"}));
    f.api.on(&format!("PUT {ISSUE}"), 200, json!({"status": "resolved"}));
    f.api.on(&format!("POST {ISSUE}comments/"), 201, json!({"id": "c"}));
    let state = || json!({"sentry_issue": {"issue_id": "4711"}, "pr": {"url": "https://github.com/acme/app/pull/5"}});

    let out = done(f.step(json!({}), state()).await);
    assert_eq!(out["s"], json!({"ok": true, "operation": "get_issue", "issue_id": "4711", "result": {"id": "4711"}}));
    let out = done(f.step(json!({"operation": "get_latest_event", "output_key": "event"}), state()).await);
    assert_eq!(out["event"]["result"], json!({"eventID": "e1"}));
    done(f.step(json!({"operation": "update_status", "status": "resolvedInNextRelease"}), state()).await);
    done(
        f.step(json!({"operation": "assign", "assignee": "team:3"}), json!({"trigger_payload": {"issue_id": 4711}}))
            .await,
    );
    done(f.step(json!({"operation": "link_pr", "pr_url": "{pr.url}", "status": "resolved"}), state()).await);
    assert_eq!(
        f.api.bodies(&format!("PUT {ISSUE}")).await,
        [json!({"status": "resolvedInNextRelease"}), json!({"assignedTo": "team:3"}), json!({"status": "resolved"})]
    );
    assert_eq!(
        f.api.bodies(&format!("POST {ISSUE}comments/")).await,
        [json!({"text": "Fix proposed in https://github.com/acme/app/pull/5"})]
    );
}

#[tokio::test]
async fn a_replayed_step_does_not_comment_again() {
    let f = Fixture::configured().await;
    let comments = format!("POST {ISSUE}comments/");
    f.api.on(&comments, 201, json!({"id": "c"}));
    f.api.on(&format!("PUT {ISSUE}"), 503, json!({})).then(&format!("PUT {ISSUE}"), 200, json!({}));
    let step = json!({"id": "s", "type": "sentry", "operation": "link_pr", "pr_url": "https://x/1", "status": "resolved",
        "issue_id": "4711", "retry": {"max_attempts": 2}});
    let node = build(&SentryStep::new(f.sentry.clone(), f.effects.clone()), step, json!([])).unwrap();
    assert!(matches!(node.run(context(json!({}))).await, Err(carrier_graph::NodeError::Transient(_))));
    let again = NodeContext { attempt: 2, ..context(json!({})) };
    let update = done(node.run(again).await);
    assert_eq!(update["s"]["result"], json!({"comment": {"id": "c"}, "issue": {}}));
    assert_eq!(f.api.bodies(&comments).await.len(), 1);
}

#[tokio::test]
async fn errors_say_what_to_do() {
    let f = Fixture::configured().await;
    for (step, text) in [
        (json!({"issue_id": "../../projects"}), "invalid Sentry issue id"),
        (json!({"issue_id": "1", "operation": "update_status", "status": "deleted"}), "unknown Sentry issue status"),
        (json!({"issue_id": "1", "operation": "link_pr", "pr_url": "x"}), "link_pr needs"),
        (json!({}), "no Sentry issue id"),
        (json!({"issue_id": "1"}), "sentry get_issue failed: Sentry answered 404 to GET /issues/1/"),
    ] {
        let message = fatal(f.step(step, json!({})).await);
        assert!(message.contains(text), "{message}");
    }
    let soft = json!({"issue_id": "1", "operation": "comment", "ignore_errors": true});
    let Ok(NodeOutcome::SoftFailed { update, .. }) = f.step(soft, json!({})).await else { panic!("not soft") };
    assert_eq!(update["s"]["ok"], false);
    let blank = Fixture::new(|_| SentryDeployment::default()).await;
    assert!(fatal(blank.step(json!({"issue_id": "1"}), json!({})).await).contains("not configured"));
    let step = json!({"id": "s", "type": "sentry", "operation": "delete_everything"});
    assert!(build(&SentryStep::new(f.sentry.clone(), f.effects.clone()), step, json!([])).is_err());
}

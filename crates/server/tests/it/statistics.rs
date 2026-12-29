//! The statistics over HTTP, from what runs really use.

use carrier_core::ports::{UsageCount, UsageKey, UsageKind, UsageLog, UsageRecord};
use carrier_core::{json, Value};
use carrier_steps::scripts::ScriptDefinition;

use crate::access::{Guarded, ADMINS_WRITE};

const SUPER: (&str, &str) = ("AUTH_SUPER_ADMIN_ROLES", "[\"ADMIN\"]");

async fn guarded() -> Guarded {
    let vars: Vec<_> = ADMINS_WRITE.into_iter().chain([SUPER]).collect();
    Guarded::with(&vars, carrier_server::plugins::all()).await
}

impl Guarded {
    /// Ask again until the answer is as wanted.
    async fn until(&self, token: &str, path: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..1000 {
            let seen = self.call(Some(token), "GET", path, json!({})).await.expect(200);
            if wanted(&seen) {
                return seen;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("{path} did not become as wanted");
    }

    async fn statistics(&self, token: &str, path: &str) -> Value {
        self.call(Some(token), "GET", &format!("/api/v1/statistics/{path}"), json!({})).await.expect(200)
    }
}

#[tokio::test]
async fn a_run_shows_in_the_statistics_of_those_who_see_its_workflow() {
    let guarded = guarded().await;
    let (ann, bob) = (guarded.token("ann", "WRITER"), guarded.token("bob", "WRITER"));
    let gate = json!({
        "id": "secret", "name": "Secret", "visibility": "private",
        "steps": [{ "id": "ask", "type": "human_approval", "message": "Go?" }],
    });
    guarded.call(Some(&ann), "POST", "/api/v1/workflows", gate).await.expect(201);
    let start = json!({ "workflow_id": "secret", "user_request": "go" });
    let run = guarded.call(Some(&ann), "POST", "/api/v1/workflows/runs", start).await.expect(200);
    let run = format!("/api/v1/workflows/runs/{}", run["id"].as_str().unwrap());
    assert_eq!(guarded.statistics(&ann, "runs").await["active_now"], 1);
    guarded.until(&ann, &run, |run| run["status"] == "waiting_approval").await;
    guarded.call(Some(&ann), "POST", &format!("{run}/reject"), json!({})).await.expect(200);
    let ended = |seen: &Value| seen["totals"]["runs"] == 1;
    let seen = guarded.until(&ann, "/api/v1/statistics/runs?period=24h", ended).await;
    assert_eq!((&seen["totals"]["runs"], &seen["totals"]["rejected"]), (&json!(1), &json!(1)));
    assert_eq!((&seen["period"], &seen["bucket"]), (&json!("24h"), &json!("hour")));
    let others = guarded.statistics(&bob, "runs").await;
    assert_eq!((&others["totals"]["runs"], &others["active_now"]), (&json!(0), &json!(0)));
    let root = guarded.token("root", "ADMIN");
    assert_eq!(guarded.statistics(&root, "runs").await["totals"]["runs"], 1);

    // Deleting the run takes nothing away.
    guarded.call(Some(&ann), "DELETE", &run, json!({})).await;
    assert_eq!(guarded.statistics(&ann, "runs").await["totals"]["runs"], 1);
    for path in ["runs?period=1y", "runs?top=0", "agents?include_system=maybe"] {
        let reply = guarded.call(Some(&ann), "GET", &format!("/api/v1/statistics/{path}"), json!({})).await;
        assert_eq!(reply.status.as_u16(), 422, "{path}");
    }
}

#[tokio::test]
async fn a_script_tells_who_uses_it_without_naming_what_is_hidden() {
    let guarded = guarded().await;
    let (ann, bob) = (guarded.token("ann", "WRITER"), guarded.token("bob", "WRITER"));
    let script = json!({
        "id": "clean", "name": "Clean", "code": "output = 1", "visibility": "public", "owner_id": "ann",
        "owner_name": "Ann", "created_at": "2026-01-01T00:00:00Z",
    });
    let services = &guarded.api.app.services;
    let script: ScriptDefinition = serde_json::from_value(script).unwrap();
    services.store.repository().put(&script).await.unwrap();
    for (id, visibility) in [("open", "public"), ("secret", "private")] {
        let workflow = json!({
            "id": id, "name": id, "visibility": visibility,
            "steps": [{ "id": "s", "type": "python", "script_id": "clean" }],
        });
        guarded.call(Some(&ann), "POST", "/api/v1/workflows", workflow).await.expect(201);
    }
    let key = UsageKey { kind: UsageKind::Script, script_id: Some("clean".into()), ..UsageKey::default() };
    services.usage.record(UsageRecord::now(key, UsageCount::once())).await;

    let mine = guarded.statistics(&ann, "scripts/clean").await;
    assert_eq!((&mine["workflow_count"], &mine["hidden_workflows"]), (&json!(2), &json!(0)));
    let theirs = guarded.statistics(&bob, "scripts").await["scripts"][0].clone();
    assert_eq!((&theirs["workflow_count"], &theirs["hidden_workflows"]), (&json!(2), &json!(1)));
    assert_eq!(theirs["workflows"], json!([{ "id": "open", "name": "open" }]));
    assert_eq!(theirs["creator"], json!({ "id": "ann", "name": "Ann" }));
    assert_eq!(theirs["uses"], 1);
    assert!(theirs["last_used_at"].is_string() && theirs["created_at"].is_string());
    let missing = "/api/v1/statistics/scripts/none";
    guarded.call(Some(&bob), "GET", missing, json!({})).await.expect(404);
}

#[tokio::test]
async fn sources_of_one_system_are_together_and_people_may_say_which() {
    let guarded = guarded().await;
    let (root, bob) = (guarded.token("root", "ADMIN"), guarded.token("bob", "WRITER"));
    for (id, visibility, method) in [("a", "public", "GET"), ("b", "public", "DELETE"), ("c", "private", "POST")] {
        let source = json!({
            "id": id, "name": id, "base_url": "https://api.example.com/v1", "visibility": visibility,
            "operations": [{ "name": "op", "method": method, "path": "/x" }],
        });
        guarded.call(Some(&root), "POST", "/api/v1/datasources", source).await.expect(201);
    }
    let answer = guarded.statistics(&bob, "datasources").await;
    let rows: Vec<_> =
        answer["datasources"].as_array().unwrap().iter().map(|row| (row["id"].clone(), row["risk"].clone())).collect();
    assert_eq!(rows, [(json!("a"), json!("read")), (json!("b"), json!("delete"))]);
    let cluster =
        |name: &str, ids: Value| json!({ "name": name, "datasource_ids": ids, "bytes_in": 0, "bytes_out": 0 });
    assert_eq!(answer["clusters"], json!([cluster("example.com", json!(["a", "b"]))]));

    let path = "/api/v1/datasources/a";
    let changed = guarded.call(Some(&root), "PUT", path, json!({ "cluster": " CRM " })).await.expect(200);
    assert_eq!(changed["cluster"], "CRM");
    let answer = guarded.statistics(&bob, "datasources").await;
    assert_eq!(answer["clusters"], json!([cluster("CRM", json!(["a"])), cluster("example.com", json!(["b"]))]));
    assert_eq!(answer["datasources"][0]["cluster_override"], "CRM");
    let long = json!({ "cluster": "x".repeat(81) });
    guarded.call(Some(&root), "PUT", path, long).await.expect(422);
    let reset = guarded.call(Some(&root), "PUT", path, json!({ "cluster": "" })).await.expect(200);
    assert!(reset.get("cluster").is_none());
}

#[tokio::test]
async fn an_event_leads_to_its_workflows_and_their_agents() {
    let guarded = guarded().await;
    let (ann, bob) = (guarded.token("ann", "WRITER"), guarded.token("bob", "WRITER"));
    let services = &guarded.api.app.services;
    let event = json!({ "id": "orders", "name": "Orders", "topic": "orders" });
    let event: carrier_integrations::pubsub::EventDefinition = serde_json::from_value(event).unwrap();
    services.store.repository().put(&event).await.unwrap();
    for (id, visibility) in [("open", "public"), ("secret", "private")] {
        let workflow = json!({
            "id": id, "name": id, "visibility": visibility,
            "steps": [
                { "id": "t", "type": "pubsub", "event": "orders", "next": "a" },
                { "id": "a", "type": "langgraph-agent", "agent_id": "carrier-default" },
            ],
        });
        guarded.call(Some(&ann), "POST", "/api/v1/workflows", workflow).await.expect(201);
    }
    let record = |workflow: Option<&str>, outcome: &str| {
        let key = UsageKey {
            kind: UsageKind::Event,
            event_id: Some("orders".into()),
            workflow_id: workflow.map(str::to_owned),
            outcome: Some(outcome.to_owned()),
            ..UsageKey::default()
        };
        services.usage.record(UsageRecord::now(key, UsageCount::once()))
    };
    for (workflow, outcome) in [(None, "received"), (Some("open"), "started"), (Some("secret"), "started")] {
        record(workflow, outcome).await;
    }
    let mine = guarded.statistics(&ann, "events").await;
    assert_eq!((&mine["events"][0]["started"], &mine["totals"]["last_hour"]), (&json!(2), &json!(1)));
    assert_eq!(mine["events"][0]["workflows"], json!(["open", "secret"]));
    let theirs = guarded.statistics(&bob, "events").await;
    assert_eq!((&theirs["events"][0]["received"], &theirs["events"][0]["started"]), (&json!(1), &json!(1)));
    assert_eq!(theirs["events"][0]["workflows"], json!(["open"]));
    assert!(!theirs.to_string().contains("secret"));
    for path in ["teams/none", "runtimes/runner:none/usage"] {
        guarded.call(Some(&bob), "GET", &format!("/api/v1/statistics/{path}"), json!({})).await.expect(404);
    }
    assert!(guarded.statistics(&bob, "runtimes").await["runtimes"].is_array());
}

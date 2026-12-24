use carrier_core::model::{Caller, Run, WorkflowDefinition};
use carrier_core::ports::{AccessPolicy, RunStore};
use carrier_core::Value;
use carrier_store::memory::MemoryStore;

use super::*;
use crate::testing::{agent_with, Owners};

struct World {
    store: MemoryStore,
    slots: Slots,
}

async fn world(agents: &[Value], runners: &[Value]) -> World {
    let store = MemoryStore::new();
    let (a, r) = (store.repository::<AgentDefinition>(), store.repository::<Runner>());
    for agent in agents {
        a.put(&serde_json::from_value(agent.clone()).unwrap()).await.unwrap();
    }
    for runner in runners {
        r.put(&serde_json::from_value(runner.clone()).unwrap()).await.unwrap();
    }
    let runs = store.runs();
    runs.create(&Run::new("r", "w", "")).await.unwrap();
    let slots = Slots::new(Arc::new(store.leases()), Arc::new(a), Arc::new(r));
    World { store, slots }
}

fn entry(id: &str) -> Entry {
    Entry { id: id.into(), run_id: "r".into(), step_id: id.into(), agent_id: "a".into(), workflow_id: "w".into() }
}

#[test]
fn keys_round_trip() {
    for key in ["agent:x", "runner:rnr-1:claude", "runner:rnr-1:"] {
        assert_eq!(RuntimeKey::parse(key).unwrap().to_string(), key);
    }
    assert_eq!(RuntimeKey::parse("other"), None);
}

#[tokio::test]
async fn the_lowest_limit_counts() {
    let on_runner = |id: &str, acp: Value, limit: Value| json!({"id": id, "default_runtime": "runner", "runner_id": "m", "acp_agent": acp, "max_concurrency": limit});
    let world = world(
        &[
            on_runner("one", json!("claude"), json!(3)),
            on_runner("two", Value::Null, json!(2)),
            on_runner("three", json!("codex"), Value::Null),
            json!({"id": "pod", "default_runtime": "k8s", "max_concurrency": 1}),
        ],
        &[json!({"id": "m", "default_agent": "claude", "agent_concurrency": {"claude": 4, "codex": 5}})],
    )
    .await;
    let limits: Vec<(String, u32)> =
        world.slots.limits().await.unwrap().iter().map(|(k, l)| (k.to_string(), *l)).collect();
    assert_eq!(limits, [("agent:pod".into(), 1), ("runner:m:claude".into(), 2), ("runner:m:codex".into(), 5)]);
}

#[tokio::test]
async fn slots_are_given_in_order_and_once() {
    let world = world(&[], &[]).await;
    let agent = agent_with("a", json!({"max_concurrency": 1}));
    let now = Utc::now();
    let ask = |id: &'static str, seconds: i64| {
        let (slots, agent) = (world.slots.clone(), agent.clone());
        let since = now + chrono::TimeDelta::seconds(seconds);
        async move {
            let mut slot = slots.slot(&agent, None, entry(id), since).await.unwrap();
            slot.try_acquire().await.unwrap()
        }
    };
    assert_eq!(ask("one", 0).await, None);
    assert_eq!(ask("three", 3).await, Some(Queued { limit: 1, position: 1, holders: 1 }));
    // It waits longer, although it asks later.
    assert_eq!(ask("two", 2).await.unwrap().position, 1);
    assert_eq!(ask("three", 3).await.unwrap().position, 2);
    assert_eq!(ask("one", 0).await, None, "holds it still, in another process too");
    world.slots.release("agent:a", "one").await.unwrap();
    assert!(ask("three", 3).await.is_some(), "not its turn");
    assert_eq!(ask("two", 2).await, None);
}

#[tokio::test]
async fn who_is_next_asks_most_often() {
    let slots = world(&[], &[]).await.slots;
    let looks = |slots: &Slots| {
        [1, 3, 500].map(|position| slots.look_again(Queued { limit: 1, position, holders: 1 }).as_millis())
    };
    assert_eq!(looks(&slots), [2000, 6000, 20_000]);
    let with = |ttl, poll| slots.clone().with_timing(Duration::from_secs(ttl), Duration::from_secs(poll));
    assert_eq!(looks(&with(120, 5)), [5000, 15_000, 20_000]);
    // A place must survive a late look.
    assert_eq!(looks(&with(3, 5)), [1000, 1000, 1000]);
    assert_eq!(looks(&with(120, 0)), [100, 300, 20_000]);
}

#[tokio::test(start_paused = true)]
async fn a_lease_lives_as_long_as_the_deployment_says() {
    let world = world(&[], &[]).await;
    let slots = world.slots.clone().with_timing(Duration::from_secs(8), Duration::from_secs(1));
    let mut slot =
        slots.slot(&agent_with("a", json!({"max_concurrency": 1})), None, entry("one"), Utc::now()).await.unwrap();
    slot.acquire().await.unwrap();
    let (held, _) = world.store.leases().inspect("agent:a").await.unwrap();
    let left = (held[0].expires_at - Utc::now()).num_seconds();
    assert!((5..=8).contains(&left), "{left}");
}

#[tokio::test]
async fn a_running_agent_gets_its_slot_back_over_the_limit() {
    let world = world(&[], &[]).await;
    let agent = agent_with("a", json!({"max_concurrency": 1}));
    let mut held = world.slots.slot(&agent, None, entry("one"), Utc::now()).await.unwrap();
    held.acquire().await.unwrap();
    let mut other = world.slots.slot(&agent, None, entry("two"), Utc::now()).await.unwrap();
    other.retake().await.unwrap();
    assert_eq!(world.store.leases().inspect("agent:a").await.unwrap().0.len(), 2);
}

#[tokio::test]
async fn without_a_limit_nothing_is_counted() {
    let world = world(&[], &[]).await;
    let mut slot = world.slots.slot(&agent_with("a", json!({})), None, entry("one"), Utc::now()).await.unwrap();
    slot.acquire().await.unwrap();
    assert_eq!(slot.key(), None);
    assert_eq!(world.store.leases().inspect("agent:a").await.unwrap(), (vec![], vec![]));
}

#[test]
fn limits_merge() {
    let current = BTreeMap::from([("claude".to_owned(), 2), ("codex".to_owned(), 1)]);
    let change = |entries: &[(&str, Option<u32>)]| entries.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect();
    let merged = merge_limits(&current, &change(&[("claude", None), ("codex", Some(0)), (" new ", Some(4))])).unwrap();
    assert_eq!(merged, BTreeMap::from([("new".to_owned(), 4)]));
    assert!(merge_limits(&current, &change(&[(" ", Some(1))])).is_err());
}

struct Everybody;

impl AccessPolicy for Everybody {
    fn can_see(&self, _: &Caller, workflow: &WorkflowDefinition) -> bool {
        workflow.id != "secret"
    }
    fn can_manage_integration(&self, _: &Caller, _: &str) -> bool {
        false
    }
}

#[tokio::test]
async fn the_view_names_who_holds_and_who_waits() {
    let world = world(&[json!({"id": "a", "max_concurrency": 1})], &[]).await;
    let workflows = world.store.repository::<WorkflowDefinition>();
    for id in ["w", "secret"] {
        workflows.put(&serde_json::from_value(json!({"id": id, "name": id})).unwrap()).await.unwrap();
    }
    let agent = agent_with("a", json!({"max_concurrency": 1}));
    let mut claims = Vec::new();
    for (since, (id, workflow_id)) in (0..).zip([("one", "w"), ("two", "w"), ("three", "secret")]) {
        let entry = Entry { workflow_id: workflow_id.into(), ..entry(id) };
        let mut slot =
            world.slots.slot(&agent, None, entry, Utc::now() + chrono::TimeDelta::seconds(since)).await.unwrap();
        if slot.try_acquire().await.unwrap().is_some() {
            slot.describe().await;
        }
        claims.push(slot);
    }
    let viewer = Viewer { caller: &Caller::System, visibility: &Owners, workflows: &workflows, policy: &Everybody };
    let rows = world.slots.view(None, &viewer).await.unwrap();
    let named = |row: &Value, id: &str| {
        assert_eq!(row["hidden"], false, "{row}");
        assert_eq!((&row["id"], &row["step_id"]), (&json!(id), &json!(id)));
        assert_eq!((&row["run_id"], &row["agent_id"], &row["workflow_id"]), (&json!("r"), &json!("a"), &json!("w")));
    };
    assert_eq!(rows.len(), 1);
    named(&rows[0]["holders"][0], "one");
    named(&rows[0]["queue"][0], "two");
    let private = &rows[0]["queue"][1];
    assert_eq!((&private["hidden"], &private["id"], &private["run_id"]), (&json!(true), &Value::Null, &Value::Null));
}

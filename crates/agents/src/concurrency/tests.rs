use std::time::Duration;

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

const KEY: &str = "runner:m:claude";

/// An agent on the machine `m`.
fn on_machine(id: &str, acp_agent: Value, limit: Value) -> Value {
    json!({"id": id, "default_runtime": "runner", "runner_id": "m", "acp_agent": acp_agent, "max_concurrency": limit})
}

fn machine(limits: Value) -> Value {
    json!({"id": "m", "default_agent": "claude", "agent_concurrency": limits})
}

impl World {
    /// A claim of agent `agent` on its machine, waiting since `since` seconds.
    async fn claim(&self, agent: &str, id: &str, since: i64) -> Slot {
        let agent = self.store.repository::<AgentDefinition>().get(agent).await.unwrap().unwrap();
        let runner = self.store.repository::<Runner>().get("m").await.unwrap();
        let since = DateTime::UNIX_EPOCH + chrono::TimeDelta::seconds(since);
        self.slots.slot(&agent, runner.as_ref(), entry(id), since).await.unwrap()
    }

    async fn held(&self, key: &str) -> Vec<String> {
        self.store.leases().inspect(key).await.unwrap().0.into_iter().map(|lease| lease.holder).collect()
    }

    async fn limits(&self) -> Vec<(String, u32)> {
        self.slots.limits().await.unwrap().iter().map(|(k, l)| (k.to_string(), *l)).collect()
    }
}

fn place(slot: Option<Queued>) -> Option<(&'static str, usize)> {
    slot.map(|queued| (queued.stage, queued.position))
}

#[tokio::test]
async fn agents_and_machines_have_limits_of_their_own() {
    let agents = [
        on_machine("one", json!("claude"), json!(3)),
        on_machine("two", Value::Null, json!(2)),
        on_machine("three", json!("codex"), Value::Null),
        json!({"id": "pod", "default_runtime": "k8s", "max_concurrency": 1}),
    ];
    let mut runner = machine(json!({"claude": 4, "codex": 5}));
    let limits = |runner: &Value| {
        let (agents, runner) = (agents.clone(), runner.clone());
        async move { world(&agents, &[runner]).await.limits().await }
    };
    let named = |claude| {
        [("agent:one", 3), ("agent:pod", 1), ("agent:two", 2), (KEY, claude), ("runner:m:codex", 5)]
            .map(|(key, limit): (&str, u32)| (key.to_owned(), limit))
    };
    assert_eq!(limits(&runner).await, named(4));
    // Its limits are not carrier's to write, so the lowest counts as ever.
    runner["source"] = json!({"repo_id": "x", "repo_name": "x", "path": "", "commit": "", "mode": "", "blob": ""});
    assert_eq!(limits(&runner).await, named(2));
}

#[tokio::test]
async fn a_machine_is_not_held_for_a_step_that_waits_for_its_agent() {
    let world = world(
        &[on_machine("a", json!("claude"), json!(1)), on_machine("b", json!("claude"), Value::Null)],
        &[machine(json!({"claude": 2}))],
    )
    .await;
    let mut first = world.claim("a", "first", 1).await;
    assert_eq!(first.keys(), ["agent:a", KEY]);
    assert_eq!(place(first.try_acquire().await.unwrap()), None);
    let mut second = world.claim("a", "second", 2).await;
    assert_eq!(place(second.try_acquire().await.unwrap()), Some(("agent", 1)));
    // It is not in the way of an agent that came later.
    let mut other = world.claim("b", "other", 3).await;
    assert_eq!(other.keys(), [KEY]);
    assert_eq!(place(other.try_acquire().await.unwrap()), None);

    // Its agent is free now, the machine is not.
    let mut late = world.claim("b", "late", 4).await;
    assert_eq!(place(late.try_acquire().await.unwrap()), Some(("runtime", 1)));
    first.release().await;
    assert_eq!(place(late.try_acquire().await.unwrap()), None);
    assert_eq!(place(second.try_acquire().await.unwrap()), Some(("runtime", 1)));
    assert_eq!((world.held("agent:a").await, world.held(KEY).await.len()), (vec!["second".to_owned()], 2));
    // While it queues there, it keeps its turn with the agent.
    let mut third = world.claim("a", "third", 0).await;
    assert_eq!(place(third.try_acquire().await.unwrap()), Some(("agent", 1)));
    other.release().await;
    assert_eq!(place(second.try_acquire().await.unwrap()), None);
    second.release().await;
    assert_eq!(place(third.try_acquire().await.unwrap()), None);
}

#[tokio::test(start_paused = true)]
async fn both_slots_are_kept_alive_and_given_back() {
    let world = world(&[on_machine("a", json!("claude"), json!(1))], &[machine(json!({"claude": 1}))]).await;
    let mut slot = world.claim("a", "one", 0).await;
    slot.acquire().await.unwrap();
    // The other process still has them, and this agent goes on.
    let mut again = world.claim("a", "again", 0).await;
    again.retake().await.unwrap();
    assert_eq!([world.held("agent:a").await.len(), world.held(KEY).await.len()], [2, 2]);
    again.release().await;
    for key in ["agent:a", KEY] {
        world.store.leases().release(key, "one").await.unwrap();
    }
    // Lost leases come back with the next beat.
    tokio::time::sleep(Duration::from_secs(31)).await;
    tokio::task::yield_now().await;
    assert_eq!([world.held("agent:a").await, world.held(KEY).await], [["one"], ["one"]]);
    slot.release().await;
    assert!(world.store.leases().keys("").await.unwrap().is_empty());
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
    let queued = Queued { stage: "agent", key: "agent:a".into(), limit: 1, position: 1, holders: 1 };
    assert_eq!(ask("three", 3).await, Some(queued));
    // It waits longer, although it asks later.
    assert_eq!(ask("two", 2).await.unwrap().position, 1);
    assert_eq!(ask("three", 3).await.unwrap().position, 2);
    assert_eq!(ask("one", 0).await, None, "holds it still, in another process too");
    world.slots.release("agent:a", "one").await.unwrap();
    assert!(ask("three", 3).await.is_some(), "not its turn");
    assert_eq!(ask("two", 2).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_lease_lives_as_long_as_the_deployment_says() {
    let world = world(&[], &[]).await;
    let slots = world.slots.clone().with_timing(SlotTiming::new(Duration::from_secs(8), Duration::from_secs(1)));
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
    assert!(slot.keys().is_empty());
    assert_eq!(world.store.leases().inspect("agent:a").await.unwrap(), (vec![], vec![]));
}

#[test]
fn limits_merge() {
    let current = BTreeMap::from([("claude".to_owned(), 2), ("codex".to_owned(), 1)]);
    let change = |entries: &[(&str, Option<u32>)]| entries.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect();
    let merged = merge_limits(&current, &change(&[("claude", None), ("codex", Some(0)), (" new ", Some(4))])).unwrap();
    assert_eq!(merged, BTreeMap::from([("new".to_owned(), 4)]));
    assert!(merge_limits(&current, &change(&[(" ", Some(1))])).is_err());
    let unnamed = BTreeMap::from([(String::new(), 2)]);
    assert!(merge_limits(&unnamed, &change(&[("", None)])).unwrap().is_empty());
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
        if let Some(queued) = slot.try_acquire().await.unwrap() {
            slot.describe(&queued.key).await;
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

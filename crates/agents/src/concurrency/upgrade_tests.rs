use carrier_core::Value;
use carrier_store::memory::MemoryStore;

use super::super::Slots;
use super::*;
use crate::testing::agent_with;

struct World {
    store: MemoryStore,
    upgrade: SeparateLimits,
}

async fn world(agents: &[(&str, Value)], runners: Value) -> World {
    let store = MemoryStore::new();
    for (id, fields) in agents {
        store.repository::<AgentDefinition>().put(&agent_with(id, fields.clone())).await.unwrap();
    }
    for runner in runners.as_array().unwrap() {
        store.repository::<Runner>().put(&serde_json::from_value(runner.clone()).unwrap()).await.unwrap();
    }
    let upgrade = SeparateLimits {
        agents: Arc::new(store.repository::<AgentDefinition>()),
        runners: Arc::new(store.repository::<Runner>()),
        values: Arc::new(store.key_values()),
    };
    World { store, upgrade }
}

fn on(machine: &str, acp_agent: Value, limit: Value) -> Value {
    json!({"default_runtime": "runner", "runner_id": machine, "acp_agent": acp_agent, "max_concurrency": limit})
}

impl World {
    async fn limits_of(&self, machine: &str) -> Value {
        json!(self.store.repository::<Runner>().get(machine).await.unwrap().unwrap().agent_concurrency)
    }

    async fn copied(&self, key: &str, limit: u32) -> Option<Vec<String>> {
        let copied = CopiedLimits(Arc::new(self.store.key_values()));
        copied.of(&LimitKey::parse(key).unwrap(), limit).await.unwrap().map(|copied| copied.agent_ids)
    }
}

#[tokio::test]
async fn machines_get_the_limits_that_counted_before() {
    let agents = [
        ("a", on("m", json!("claude"), json!(3))),
        ("b", on("m", Value::Null, json!(2))),
        ("c", on("m", json!("codex"), json!(9))),
        ("free", on("m", json!("gemini"), Value::Null)),
        ("unnamed", on("plain", Value::Null, json!(1))),
        ("synced", on("git", json!("claude"), json!(1))),
        ("pooled", json!({"default_runtime": "pool", "pool_id": "p", "max_concurrency": 1})),
        ("pod", json!({"default_runtime": "k8s", "max_concurrency": 1})),
    ];
    let source = json!({"repo_id": "x", "repo_name": "x", "path": "", "commit": "", "mode": "", "blob": ""});
    let runners = json!([
        {"id": "m", "default_agent": "claude", "agent_concurrency": {"claude": 4, "codex": 5}},
        {"id": "plain"},
        {"id": "git", "agent_concurrency": {"claude": 6}, "source": source},
        {"id": "idle", "agent_concurrency": {"claude": 6}},
    ]);
    let world = world(&agents, runners).await;
    world.upgrade.run().await.unwrap();
    assert_eq!(world.limits_of("m").await, json!({"claude": 2, "codex": 5}));
    assert_eq!(world.limits_of("plain").await, json!({"": 1}));
    assert_eq!(world.limits_of("git").await, json!({"claude": 6}));
    assert_eq!(world.limits_of("idle").await, json!({"claude": 6}));
    assert_eq!(world.copied("runner:m:claude", 2).await, Some(vec!["b".to_owned()]));
    assert_eq!(world.copied("runner:plain:", 1).await, Some(vec!["unnamed".to_owned()]));
    assert_eq!(world.copied("runner:m:claude", 3).await, None, "changed since");
    assert_eq!(world.copied("runner:m:codex", 5).await, None, "its own");

    // What an older version computes from the result is the same.
    let all = world.upgrade.agents.list().await.unwrap();
    let machine = world.upgrade.runners.get("m").await.unwrap().unwrap();
    assert_eq!(json!(lowest_limits(&machine, &all)), json!({"claude": 2, "codex": 5}));
}

#[tokio::test]
async fn limits_are_copied_once() {
    let runners = json!([{"id": "m", "agent_concurrency": {"claude": 4}}]);
    let world = world(&[("a", on("m", json!("claude"), json!(2)))], runners).await;
    let (one, other) = tokio::join!(world.upgrade.run(), world.upgrade.run());
    one.unwrap();
    other.unwrap();
    assert_eq!(world.limits_of("m").await, json!({"claude": 2}));
    // Somebody raises it; the next start leaves it alone.
    let raise = |runner: &mut Runner| runner.agent_concurrency.insert("claude".into(), 8).is_some();
    edit(&*world.upgrade.runners, "m", raise).await.unwrap();
    world.upgrade.run().await.unwrap();
    assert_eq!(world.limits_of("m").await, json!({"claude": 8}));
    let slots = Slots::new(
        Arc::new(world.store.leases()),
        Arc::clone(&world.upgrade.agents),
        Arc::clone(&world.upgrade.runners),
    );
    let limits: Vec<_> = slots.limits().await.unwrap().into_iter().map(|(key, l)| (key.to_string(), l)).collect();
    assert_eq!(limits, [("agent:a".to_owned(), 2), ("runner:m:claude".to_owned(), 8)]);
}

use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::AgentDefinition;
use carrier_core::ports::{AgentRuntime, Launched, LeaseStore};
use carrier_core::{json, Value};
use chrono::Utc;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::model::PoolAssignment;
use crate::pools::{PoolStores, RuntimePools};
use crate::runtimes::{PoolRuntime, PoolTimes, RunnerRuntime};
use crate::testing::{agent_with, Bench, Owners};

const TTL: Duration = Duration::from_secs(60);

fn runner_runtime(bench: &Bench) -> Arc<RunnerRuntime> {
    let (desk, hub, runners) = (bench.desk.clone(), bench.hub.clone(), bench.runners.clone());
    Arc::new(RunnerRuntime::new(desk, hub, runners, "http://carrier", Duration::from_secs(600)))
}

async fn machine(bench: &Bench, id: &str) {
    bench
        .runners
        .put(&serde_json::from_value(json!({"id": id, "name": id, "agents": ["claude"]})).unwrap())
        .await
        .unwrap();
}

fn on_machine(id: &str, fields: Value) -> AgentDefinition {
    let mut agent = json!({"protocol": "acp", "default_runtime": "runner", "runner_id": id, "acp_agent": "claude"});
    agent.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    agent_with(&format!("on-{id}"), agent)
}

/// What the runtime says to a look at the task; `None`: launch it.
async fn look(
    runtime: &dyn AgentRuntime,
    bench: &Bench,
    id: &str,
    agent: &AgentDefinition,
) -> Result<Option<Duration>> {
    let task = bench.task(id, id, agent.clone()).await;
    Ok(runtime.look(task, CancellationToken::new()).await?.map(|launched| match launched {
        Launched::Again { after } => after,
        other => panic!("{other:?}"),
    }))
}

#[tokio::test]
async fn a_task_queues_without_holding_anything() {
    let bench = Bench::new().await;
    let agent = agent_with("a", json!({"max_concurrency": 1}));
    let admit = |id: &'static str| {
        let (bench, agent) = (&bench, agent.clone());
        async move {
            let job = bench.desk.assignment(bench.task(id, id, agent).await).unwrap();
            let mut slot = bench.desk.slot(&job, None).await.unwrap();
            let after = bench.desk.admit(&job, &mut slot).await.unwrap();
            job.notes.flush().await;
            after
        }
    };
    assert_eq!(admit("one").await, None);
    assert_eq!(admit("two").await, Some(Duration::from_secs(2)));
    assert_eq!(admit("two_b").await, Some(Duration::from_secs(4)));
    let note = bench.state().await["_queue_wait_two"].clone();
    assert_eq!(
        (&note["key"], &note["position"], &note["holders"], &note["limit"], &note["agent_id"]),
        (&json!("agent:a"), &json!(1), &json!(1), &json!(1), &json!("a"))
    );
    // Freed with the run although it holds no slot yet.
    assert_eq!(bench.record("two_b").await.slot.as_deref(), Some("agent:a"));

    bench.desk.slots.release("agent:a", "one").await.unwrap();
    assert!(admit("two_b").await.is_some(), "it came later");
    assert_eq!(bench.state().await["_queue_wait_two"], note, "written only when it changes");
    assert_eq!(admit("two").await, None);
    let state = bench.state().await;
    assert!(!state.contains_key("_queue_wait_two"));
    assert_eq!(state["_agent_progress_two"], json!(["⏳ queued for agent:a (position 1, limit 1)", "▶ slot acquired"]));
    assert_eq!(bench.record("two").await.wait, None);
}

#[tokio::test]
async fn a_task_queues_for_its_agent_and_then_for_its_machine() {
    let bench = Bench::new().await;
    for id in ["m", "n"] {
        let runner = json!({"id": id, "name": id, "agents": ["claude"], "agent_concurrency": {"claude": 1}});
        bench.runners.put(&serde_json::from_value(runner).unwrap()).await.unwrap();
    }
    let agent = on_machine("m", json!({"max_concurrency": 1}));
    let admit = |id: &'static str, machine: &'static str| {
        let (bench, agent) = (&bench, agent.clone());
        async move {
            let job = bench.desk.assignment(bench.task(id, id, agent).await).unwrap();
            let runner = bench.runners.get(machine).await.unwrap().unwrap();
            let mut slot = bench.desk.slot(&job, Some(&runner)).await.unwrap();
            let waits = bench.desk.admit(&job, &mut slot).await.unwrap().is_some();
            job.notes.flush().await;
            waits
        }
    };
    let leases = bench.store.leases();
    let busy = "runner:m:claude";
    assert!(leases.acquire(busy, "somebody", 1, TTL, Utc::now()).await.unwrap());
    assert!(leases.acquire("agent:on-m", "another", 1, TTL, Utc::now()).await.unwrap());
    assert!(admit("t", "m").await);
    let stage = |state: &carrier_core::Object| json!([state["_queue_wait_t"]["stage"], state["_queue_wait_t"]["key"]]);
    assert_eq!(stage(&bench.state().await), json!(["agent", "agent:on-m"]));
    assert!(leases.inspect(busy).await.unwrap().1.is_empty(), "one queue at a time");
    leases.release("agent:on-m", "another").await.unwrap();
    assert!(admit("t", "m").await);
    assert_eq!(stage(&bench.state().await), json!(["runtime", busy]));
    let record = bench.record("t").await;
    assert_eq!((record.slots, record.slot.as_deref()), (vec!["agent:on-m".to_owned(), busy.to_owned()], Some(busy)));

    // Its pool moves it to a machine that is free: it leaves the other queue.
    assert!(!admit("t", "n").await);
    assert!(leases.inspect(busy).await.unwrap().1.is_empty());
    assert_eq!(bench.record("t").await.slots, ["agent:on-m", "runner:n:claude"]);
    let state = bench.state().await;
    assert!(!state.contains_key("_queue_wait_t"));
    let lines = [
        "⏳ queued for agent:on-m (position 1, limit 1)",
        "⏳ queued for runner:m:claude (position 1, limit 1)",
        "▶ slot acquired",
    ];
    assert_eq!(state["_agent_progress_t"], json!(lines));
}

#[tokio::test]
async fn a_task_waits_for_its_machine_only_so_long() {
    let bench = Bench::new().await;
    machine(&bench, "m").await;
    let (runtime, agent) = (runner_runtime(&bench), on_machine("m", json!({})));
    assert_eq!(look(&*runtime, &bench, "t", &agent).await.unwrap(), Some(LOOK_FOR_MACHINE));
    let note = bench.state().await["_runner_wait_t"].clone();
    assert_eq!((&note["runner_id"], &note["runner_name"]), (&json!("m"), &json!("m")));
    // After a restart the wait goes on, it does not begin anew.
    bench.age_wait("t", 500).await;
    assert!(look(&*runtime, &bench, "t", &agent).await.unwrap().is_some());
    bench.hub.set_here("m", true);
    assert_eq!(look(&*runtime, &bench, "t", &agent).await.unwrap(), None);
    assert!(!bench.state().await.contains_key("_runner_wait_t"));

    bench.hub.set_here("m", false);
    look(&*runtime, &bench, "u", &agent).await.unwrap();
    bench.age_wait("u", 700).await;
    let error = look(&*runtime, &bench, "u", &agent).await.unwrap_err().to_string();
    assert_eq!(error, "[step 'u'] machine 'm' is offline: runner m did not come online within 600s");
    assert_eq!(bench.record("u").await.status, TaskStatus::Failed);
    assert!(!bench.state().await.contains_key("_runner_wait_u"));
}

#[tokio::test]
async fn a_machine_of_another_replica_is_waited_for_and_explained() {
    let bench = Bench::new().await;
    machine(&bench, "m").await;
    let leases = bench.store.leases();
    assert!(leases.acquire("runner-online:m", "other", 9, TTL, Utc::now()).await.unwrap());
    let (runtime, agent) = (runner_runtime(&bench), on_machine("m", json!({})));
    look(&*runtime, &bench, "t", &agent).await.unwrap();
    bench.age_wait("t", 100_000).await;
    assert_eq!(look(&*runtime, &bench, "t", &agent).await.unwrap(), Some(LOOK_FOR_MACHINE), "no failure");
    let state = bench.state().await;
    assert_eq!(state["_runner_wait_t"]["reason"], "connected to another carrier replica");
    assert!(state["_agent_progress_t"][0].as_str().unwrap().contains("run one carrier replica"));

    // Gone there as well: now the machine is offline, from now on.
    leases.release("runner-online:m", "other").await.unwrap();
    assert!(look(&*runtime, &bench, "t", &agent).await.unwrap().is_some());
    assert_eq!(bench.record("t").await.wait.unwrap().kind, WaitKind::Machine);
}

#[tokio::test]
async fn a_process_that_leaves_decides_nothing_about_its_machines() {
    let bench = Bench::new().await;
    machine(&bench, "m").await;
    let (runtime, agent) = (runner_runtime(&bench), on_machine("m", json!({})));
    look(&*runtime, &bench, "t", &agent).await.unwrap();
    bench.age_wait("t", 100_000).await;
    bench.hub.retire();
    assert!(look(&*runtime, &bench, "t", &agent).await.unwrap().is_some());
}

/// A pool `p` with a member per machine, all of them offline.
async fn pool_of(bench: &Bench, machines: &[&str], wait: Option<Duration>) -> PoolRuntime {
    let stores = PoolStores {
        pools: Arc::new(bench.store.repository()),
        assignments: Arc::new(bench.store.repository::<PoolAssignment>()),
        agents: bench.agents.clone(),
        runners: bench.runners.clone(),
        runs: bench.desk.runs.clone(),
    };
    let members: Vec<Value> = machines.iter().map(|m| json!({ "agent_id": format!("on-{m}") })).collect();
    let pool = json!({"id": "p", "name": "Pool", "members": members});
    stores.pools.put(&serde_json::from_value(pool).unwrap()).await.unwrap();
    for id in machines {
        machine(bench, id).await;
        bench.agents.put(&on_machine(id, json!({"name": id}))).await.unwrap();
    }
    let pools = Arc::new(RuntimePools::new(stores, bench.hub.clone(), Arc::new(Owners)));
    let times = PoolTimes { grace: Duration::from_secs(120), wait };
    PoolRuntime::new(bench.desk.clone(), pools, runner_runtime(bench), times)
}

#[tokio::test]
async fn a_pool_task_waits_for_a_member_and_moves_on() {
    let bench = Bench::new().await;
    let runtime = pool_of(&bench, &["m", "n"], None).await;
    let agent = agent_with("pooled", json!({"protocol": "acp", "default_runtime": "pool", "pool_id": "p"}));
    let look = |id: &'static str| look(&runtime, &bench, id, &agent);
    assert!(look("t").await.unwrap().is_some());
    bench.age_wait("t", 100_000).await;
    assert!(look("t").await.unwrap().is_some(), "waits for ever");
    assert_eq!(bench.state().await["_pool_wait_t"]["pool_name"], "Pool");

    bench.hub.set_here("n", true);
    assert_eq!(look("t").await.unwrap(), None);
    assert_eq!(bench.record("t").await.pool.member.as_deref(), Some("on-n"));
    assert!(!bench.state().await.contains_key("_pool_wait_t"));

    // Its machine goes away before the work begins: first it is waited for,
    // then the task moves to the other one.
    bench.hub.set_here("n", false);
    bench.hub.set_here("m", true);
    assert!(look("t").await.unwrap().is_some());
    assert!(bench.state().await.contains_key("_runner_wait_t"));
    bench.age_wait("t", 130).await;
    assert_eq!(look("t").await.unwrap(), None);
    let record = bench.record("t").await;
    assert_eq!((record.pool.member.as_deref(), record.status), (Some("on-m"), TaskStatus::Working));
    let lines = bench.state().await["_agent_progress_t"].clone();
    let lines: Vec<&str> = lines.as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert_eq!(lines.last(), Some(&"runtime pool: running on 'm' (machine 'm')"), "{lines:?}");
    assert_eq!(lines.iter().filter(|l| l.starts_with("runtime pool: running on")).count(), 2, "{lines:?}");
}

#[tokio::test]
async fn the_patience_with_a_pool_ends_unless_another_replica_has_a_member() {
    let bench = Bench::new().await;
    let runtime = pool_of(&bench, &["m"], Some(Duration::from_secs(30))).await;
    let agent = agent_with("pooled", json!({"protocol": "acp", "default_runtime": "pool", "pool_id": "p"}));
    let look = |id: &'static str| look(&runtime, &bench, id, &agent);
    look("t").await.unwrap();
    bench.age_wait("t", 40).await;
    let leases = bench.store.leases();
    leases.acquire("runner-online:m", "other", 9, TTL, Utc::now()).await.unwrap();
    assert!(look("t").await.unwrap().is_some());
    assert_eq!(bench.state().await["_pool_wait_t"]["reason"], "members are connected to another carrier replica");
    leases.release("runner-online:m", "other").await.unwrap();
    let error = look("t").await.unwrap_err().to_string();
    assert_eq!(error, "no member of runtime pool 'Pool' came online within 30s (1 member(s))");
}

use std::time::Duration;

use carrier_core::model::{Permission, Run, RunStatus};
use carrier_store::memory::MemoryStore;

use super::*;
use crate::default_agent::{ensure_default_agent, OwnerRuntimes, DEFAULT_AGENT_ID};
use crate::model::{AgentAuth, SignedIn};
use crate::testing::{user, Owners};
use crate::usage::RuntimeSelection;

struct World {
    store: MemoryStore,
    hub: Arc<RunnerHub>,
    pools: Arc<RuntimePools>,
}

const PATIENT: Patience = Patience { grace: Duration::from_secs(120), wait: None };

impl World {
    /// A pool `p` of public machines owned by `o`; each is one member.
    async fn new(machines: &[&str]) -> Self {
        let store = MemoryStore::new();
        let runners = Arc::new(store.repository::<Runner>());
        let hub = Arc::new(RunnerHub::new("here", runners.clone(), Arc::new(store.leases())));
        let stores = PoolStores {
            pools: Arc::new(store.repository()),
            assignments: Arc::new(store.repository()),
            agents: Arc::new(store.repository()),
            runners,
            runs: Arc::new(store.runs()),
        };
        let pools = Arc::new(RuntimePools::new(stores, hub.clone(), Arc::new(Owners)));
        let pool = json!({"id": "p", "name": "Pool", "visibility": "public", "owner_id": "lead"});
        pools.pools.put(&serde_json::from_value(pool).unwrap()).await.unwrap();
        let world = Self { store, hub, pools };
        world.store.runs().create(&Run::new("r", "w", "")).await.unwrap();
        for name in machines {
            world.machine(name, json!({})).await;
            world.pools.join(&user("o", &[]), "p", name).await.unwrap();
        }
        world
    }

    async fn machine(&self, name: &str, agent: Value) {
        let mut runner = json!({"id": format!("m-{name}"), "name": name, "os": "linux", "agents": ["claude"], "default_agent": "claude"});
        runner["owner_id"] = json!("o");
        self.pools.runners.put(&serde_json::from_value(runner).unwrap()).await.unwrap();
        let mut fields = json!({"id": name, "name": name, "default_runtime": "runner", "runner_id": format!("m-{name}"), "protocol": "acp", "owner_id": "o", "owner_name": "O", "visibility": "public"});
        fields.as_object_mut().unwrap().extend(agent.as_object().unwrap().clone());
        self.pools.agents.put(&serde_json::from_value(fields).unwrap()).await.unwrap();
        self.hub.set_here(&format!("m-{name}"), true);
    }

    async fn limit(&self, name: &str, limited: bool) {
        let limit = limited.then(|| AgentLimit { updated_at: Some(Utc::now()), ..AgentLimit::default() });
        self.hub.set_limit(&format!("m-{name}"), "claude", limit).await.unwrap();
    }

    /// What the machine of `name` says about its login.
    async fn login(&self, name: &str, signed_in: SignedIn) {
        let mut runner = self.pools.runners.get(&format!("m-{name}")).await.unwrap().unwrap();
        runner.agent_auth.insert("claude".into(), AgentAuth { signed_in, checked_at: None });
        self.pools.runners.put(&runner).await.unwrap();
    }

    fn offline(&self, name: &str) {
        self.hub.set_here(&format!("m-{name}"), false);
    }

    async fn assign(&self, run: &str, lost: Option<&str>) -> String {
        self.try_assign(run, lost, PATIENT).await.unwrap()
    }

    /// Ask until there is a member, as a step does; time is tokio's.
    async fn try_assign(&self, run: &str, lost: Option<&str>, patience: Patience) -> Result<String> {
        let mut began = tokio::time::Instant::now();
        let mut waiting = Waiting::No;
        loop {
            let since = Utc::now() - began.elapsed();
            waiting = match waiting {
                Waiting::No => Waiting::No,
                Waiting::ForOwn(_) => Waiting::ForOwn(since),
                Waiting::ForAny(_) => Waiting::ForAny(since),
            };
            let next = match self.pools.assign("p", run, lost, patience, waiting).await? {
                Choice::Member(found) => return Ok(found.member.agent.id),
                Choice::WaitForOwn(_) => Waiting::ForOwn(Utc::now()),
                Choice::WaitForAny { .. } => Waiting::ForAny(Utc::now()),
            };
            if std::mem::discriminant(&next) != std::mem::discriminant(&waiting) {
                (waiting, began) = (next, tokio::time::Instant::now());
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }
}

#[tokio::test]
async fn only_the_owner_adds_an_agent() {
    let world = World::new(&[]).await;
    world.machine("a", json!({})).await;
    world.machine("pod", json!({"default_runtime": "k8s"})).await;
    world.machine("http", json!({"protocol": "http-poll"})).await;
    let owner = user("o", &[]);
    let admin = user("boss", &[Permission::SuperAdmin]);
    let keyed = Caller::ApiKey { permissions: [Permission::Admin].into() };
    assert!(matches!(world.pools.join(&admin, "p", "a").await, Err(Error::Forbidden(_))));
    assert!(matches!(world.pools.join(&keyed, "p", "a").await, Err(Error::Forbidden(_))));
    for wrong in ["pod", "http"] {
        assert!(matches!(world.pools.join(&owner, "p", wrong).await, Err(Error::BadRequest(_))), "{wrong}");
    }
    assert!(matches!(world.pools.join(&owner, "nope", "a").await, Err(Error::NotFound(_))));
    for _ in 0..2 {
        let pool = world.pools.join(&owner, "p", "a").await.unwrap();
        assert_eq!(pool.members.len(), 1);
        assert_eq!(pool.members[0].added_by.as_deref(), Some("o"));
    }
    assert!(matches!(world.pools.leave(&user("x", &[]), "p", "a").await, Err(Error::Forbidden(_))));
    assert!(world.pools.leave(&user("lead", &[]), "p", "a").await.unwrap().members.is_empty());
    assert!(matches!(world.pools.leave(&owner, "p", "a").await, Err(Error::NotFound(_))));
}

#[tokio::test]
async fn runs_take_turns_and_keep_their_member() {
    let world = World::new(&["a", "b", "c"]).await;
    let mut seen = Vec::new();
    for run in ["1", "2", "3", "4", "1", "2"] {
        seen.push(world.assign(run, None).await);
    }
    assert_eq!(seen, ["a", "b", "c", "a", "a", "b"]);
    world.offline("b");
    assert_eq!(world.assign("6", None).await, "c", "b's turn, but it is offline");
}

#[tokio::test]
async fn members_out_of_quota_are_a_last_resort() {
    let world = World::new(&["a", "b"]).await;
    world.limit("a", true).await;
    assert_eq!(world.assign("1", None).await, "b");
    world.limit("b", true).await;
    assert_eq!(world.assign("1", None).await, "b", "nobody else has quota either");
    assert!(!world.pools.has_capacity("pool:p").await.unwrap());
    world.limit("a", false).await;
    assert!(world.pools.has_capacity("pool:p").await.unwrap());
    assert_eq!(world.assign("1", None).await, "a", "leaves the member without quota");
    let stored = world.pools.assignments.get("p:1").await.unwrap().unwrap();
    assert_eq!(stored.previous, ["b"]);
}

#[tokio::test]
async fn members_that_are_signed_out_come_last() {
    let world = World::new(&["a", "b", "c"]).await;
    world.login("a", SignedIn::No).await;
    world.login("b", SignedIn::Unknown).await;
    assert_eq!(world.assign("1", None).await, "b", "a's turn, but it is signed out");
    world.limit("c", true).await;
    world.login("b", SignedIn::No).await;
    assert!(!world.pools.has_capacity("pool:p").await.unwrap());
    assert_eq!(world.assign("2", None).await, "c", "waiting for quota gets further than a missing login");
    world.offline("c");
    assert_eq!(world.assign("3", None).await, "a", "nobody else: its step says what is wrong");
    // Once another member can work, the run does not stay.
    world.login("b", SignedIn::Yes).await;
    assert_eq!(world.assign("3", None).await, "b");
}

#[tokio::test(start_paused = true)]
async fn a_run_moves_on_when_its_member_is_gone() {
    let world = World::new(&["a", "b"]).await;
    assert_eq!(world.assign("1", None).await, "a");
    assert_eq!(world.assign("1", Some("a")).await, "b", "lost although connected again");
    world.offline("b");
    assert_eq!(world.assign("1", None).await, "a", "after the grace time");
}

#[tokio::test(start_paused = true)]
async fn with_nobody_connected_the_first_to_come_back_is_taken() {
    let world = World::new(&["a", "b"]).await;
    assert_eq!(world.assign("1", None).await, "a");
    world.offline("a");
    world.offline("b");
    let short = Patience { grace: Duration::from_secs(1), wait: Some(Duration::from_secs(30)) };
    let error = world.try_assign("1", Some("a"), short).await.unwrap_err().to_string();
    assert_eq!(error, "no member of runtime pool 'Pool' came online within 30s (2 member(s))");
    let hub = world.hub.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3600)).await;
        hub.set_here("m-a", true);
    });
    assert_eq!(world.assign("1", Some("a")).await, "a");
}

#[tokio::test]
async fn parallel_steps_agree() {
    let world = World::new(&["a", "b", "c"]).await;
    let (x, y, z) = tokio::join!(world.assign("1", None), world.assign("1", None), world.assign("1", None));
    assert!(x == y && y == z, "{x} {y} {z}");
}

#[tokio::test]
async fn presentation() {
    let world = World::new(&["a", "b", "c"]).await;
    world.offline("b");
    world.limit("a", true).await;
    world.login("a", SignedIn::Yes).await;
    world.pools.agents.delete("c").await.unwrap();
    for (run, status) in [("run-1", RunStatus::Running), ("run-2", RunStatus::Completed)] {
        world.store.runs().create(&Run { status, ..Run::new(run, "w", "") }).await.unwrap();
        world.pools.assignments.insert(&PoolAssignment::new("p", run, "a")).await.unwrap();
    }
    let pool = world.pools.pools.get("p").await.unwrap().unwrap();
    let shown = world.pools.present(&pool).await.unwrap();
    let member = |i: usize, key: &str| shown["members"][i][key].clone();
    assert_eq!(
        (member(0, "online"), member(0, "limited_until"), member(0, "owner_name")),
        (json!(true), json!("unknown"), json!("O"))
    );
    let logins = (member(0, "signed_in"), member(1, "signed_in"), member(2, "signed_in"));
    assert_eq!(logins, (json!("yes"), json!("unknown"), json!("unknown")));
    let states = [0, 1, 2].map(|i| member(i, "availability")["state"].clone());
    assert_eq!(states, [json!("out_of_quota"), json!("offline"), Value::Null]);
    assert_eq!(member(0, "quota"), json!([]));
    assert_eq!(member(0, "runs").as_array().unwrap().len(), 1);
    assert_eq!((member(1, "online"), member(1, "usable")), (json!(false), json!(true)));
    assert_eq!((member(2, "usable"), member(2, "name")), (json!(false), Value::Null));
    for (key, expected) in [
        ("member_count", json!(3)),
        ("platforms", json!({"linux": 2})),
        ("agents", json!({"claude": 2})),
        ("agents_online", json!({"claude": 1})),
        ("online_count", json!(1)),
        ("available_count", json!(0)),
    ] {
        assert_eq!(shown[key], expected, "{key}");
    }
    assert_eq!(shown.get("cursor"), None);
    world.limit("a", false).await;
    for (signed_in, available) in [(SignedIn::No, 0), (SignedIn::Yes, 1)] {
        world.login("a", signed_in).await;
        assert_eq!(world.pools.present(&pool).await.unwrap()["available_count"], available);
    }
}

#[tokio::test]
async fn deleting() {
    let world = World::new(&["a"]).await;
    world.pools.forget_agent("a").await.unwrap();
    let pool = world.pools.pools.get("p").await.unwrap().unwrap();
    assert!(pool.members.is_empty());
    world.pools.check_deletable(&pool).await.unwrap();
    world.machine("user", json!({"default_runtime": "pool", "pool_id": "p"})).await;
    let error = world.pools.check_deletable(&pool).await.unwrap_err().to_string();
    assert_eq!(error, "Runtime pool 'p' is used by agent(s) user; point them elsewhere first");
}

#[tokio::test]
async fn the_default_agent_runs_where_its_owner_can() {
    let world = World::new(&["a"]).await;
    let owners =
        OwnerRuntimes { runners: world.pools.runners.clone(), hub: world.hub.clone(), pools: world.pools.clone() };
    let on_machine = RuntimeSelection::Runner { runner_id: "m-a".into(), acp_agent: Some("claude".into()) };
    for (owner, expected) in [
        (None, RuntimeSelection::Default),
        (Some("o"), on_machine),
        (Some("lead"), RuntimeSelection::Pool { pool_id: "p".into() }),
        (Some("x"), RuntimeSelection::Default),
    ] {
        assert_eq!(owners.of(owner).await.unwrap(), expected, "{owner:?}");
    }
    world.offline("a");
    assert_eq!(owners.of(Some("lead")).await.unwrap(), RuntimeSelection::Default);
}

#[tokio::test]
async fn the_default_agent_passes_over_machines_that_are_signed_out() {
    let world = World::new(&["a", "b"]).await;
    let owners =
        OwnerRuntimes { runners: world.pools.runners.clone(), hub: world.hub.clone(), pools: world.pools.clone() };
    let on = |id: &str| RuntimeSelection::Runner { runner_id: id.into(), acp_agent: Some("claude".into()) };
    let pool = RuntimeSelection::Pool { pool_id: "p".into() };
    world.login("a", SignedIn::No).await;
    assert_eq!(owners.of(Some("o")).await.unwrap(), on("m-b"));
    assert_eq!(owners.of(Some("lead")).await.unwrap(), pool);
    world.login("b", SignedIn::No).await;
    assert_eq!(owners.of(Some("o")).await.unwrap(), on("m-a"), "nothing else: its step says what is wrong");
    assert_eq!(owners.of(Some("lead")).await.unwrap(), pool);
}

#[tokio::test]
async fn the_default_agent_is_restored() {
    let store = MemoryStore::new();
    let agents = store.repository::<AgentDefinition>();
    ensure_default_agent(&agents).await.unwrap();
    let mut agent = agents.get(DEFAULT_AGENT_ID).await.unwrap().unwrap();
    assert!(agent.builtin);
    let created = agent.created_at;
    agent.name = "Mine".into();
    agent.max_concurrency = Some(2);
    agents.put(&agent).await.unwrap();
    ensure_default_agent(&agents).await.unwrap();
    let agent = agents.get(DEFAULT_AGENT_ID).await.unwrap().unwrap();
    assert_eq!((agent.name.as_str(), agent.max_concurrency, agent.created_at), ("Default agent", Some(2), created));
}

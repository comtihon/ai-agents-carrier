//! On paused time: waits cost nothing and heartbeats age by the same clock.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::KeyValueStore;
use carrier_core::{Error, Result, Value};
use carrier_store::memory::MemoryKeyValueStore;
use carrier_store::MemoryStore;
use carrier_workflow::instance::{InstanceConfig, InstanceIdentity, InstanceRole, InstanceState, InstanceTakeover};
use tokio::task::JoinHandle;
use tokio::time::sleep;

type Log = Arc<Mutex<Vec<String>>>;

struct Role(String, Log);

#[async_trait]
impl InstanceRole for Role {
    async fn activate(&self) -> Result<()> {
        self.1.lock().unwrap().push(format!("{} active", self.0));
        Ok(())
    }

    async fn hand_over(&self) -> Result<()> {
        self.1.lock().unwrap().push(format!("{} handed over", self.0));
        Ok(())
    }
}

/// A store that can be down.
struct Database {
    inner: MemoryKeyValueStore,
    down: AtomicBool,
}

impl Database {
    fn check(&self) -> Result<()> {
        if self.down.load(Ordering::SeqCst) {
            return Err(Error::Unavailable("database".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl KeyValueStore for Database {
    async fn get(&self, namespace: &str, key: &str) -> Result<Option<Value>> {
        self.check()?;
        self.inner.get(namespace, key).await
    }

    async fn set(&self, namespace: &str, key: &str, value: Value, ttl: Option<Duration>) -> Result<()> {
        self.check()?;
        self.inner.set(namespace, key, value, ttl).await
    }

    async fn set_once(&self, namespace: &str, key: &str, value: Value, ttl: Option<Duration>) -> Result<bool> {
        self.check()?;
        self.inner.set_once(namespace, key, value, ttl).await
    }

    async fn take(&self, namespace: &str, key: &str) -> Result<Option<Value>> {
        self.check()?;
        self.inner.take(namespace, key).await
    }

    async fn delete(&self, namespace: &str, key: &str) -> Result<bool> {
        self.check()?;
        self.inner.delete(namespace, key).await
    }

    async fn keys(&self, namespace: &str) -> Result<Vec<String>> {
        self.check()?;
        self.inner.keys(namespace).await
    }
}

struct Cloud {
    store: Arc<Database>,
    log: Log,
    config: InstanceConfig,
}

impl Cloud {
    fn new() -> Self {
        let store = Database { inner: MemoryStore::new().key_values(), down: AtomicBool::new(false) };
        Self { store: Arc::new(store), log: Log::default(), config: InstanceConfig::default() }
    }

    fn boot(&self, name: &str) -> (Arc<InstanceTakeover>, JoinHandle<()>) {
        let instance = self.create(name);
        (Arc::clone(&instance), start(&instance))
    }

    /// An instance's clock starts here, at the real time: create those that
    /// judge each other's age together, before paused time moves.
    fn create(&self, name: &str) -> Arc<InstanceTakeover> {
        let identity = InstanceIdentity { instance_id: name.into(), revision: String::new(), host: String::new() };
        let role = Arc::new(Role(name.into(), Arc::clone(&self.log)));
        Arc::new(InstanceTakeover::new(self.store.clone(), identity, self.config.clone(), role))
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn down(&self, down: bool) {
        self.store.down.store(down, Ordering::SeqCst);
    }
}

fn start(instance: &Arc<InstanceTakeover>) -> JoinHandle<()> {
    let instance = Arc::clone(instance);
    tokio::spawn(async move { instance.run().await })
}

fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

#[tokio::test(start_paused = true)]
async fn the_newest_instance_with_traffic_takes_over_after_the_old_one_let_go() {
    let cloud = Cloud::new();
    let (old, old_task) = cloud.boot("old");
    sleep(secs(11)).await;
    assert_eq!(old.state(), InstanceState::Active);

    let (new, _task) = cloud.boot("new");
    sleep(secs(120)).await;
    // Deployed, but nobody talks to it.
    assert_eq!((old.state(), new.state()), (InstanceState::Active, InstanceState::Starting));
    new.saw_traffic();
    sleep(secs(20)).await;
    assert_eq!((old.state(), new.state()), (InstanceState::Yielded, InstanceState::Active));
    assert!(old_task.is_finished());
    assert_eq!(cloud.log(), ["old active", "old handed over", "new active"]);
}

#[tokio::test(start_paused = true)]
async fn of_two_starting_at_once_one_serves() {
    let cloud = Cloud::new();
    let (a, _a) = cloud.boot("a");
    let (b, _b) = cloud.boot("b");
    a.saw_traffic();
    b.saw_traffic();
    sleep(secs(60)).await;
    let mut states = [a.state(), b.state()];
    states.sort_by_key(|s| *s != InstanceState::Active);
    assert_eq!(states, [InstanceState::Active, InstanceState::Yielded]);
    assert_eq!(cloud.log().last().unwrap().split(' ').nth(1), Some("active"));
}

#[tokio::test(start_paused = true)]
async fn a_dead_predecessor_is_not_waited_for_and_a_stopped_one_neither() {
    let cloud = Cloud::new();
    let [crashed, next, last] = ["crashed", "next", "last"].map(|name| cloud.create(name));
    let task = start(&crashed);
    sleep(secs(11)).await;
    task.abort();
    sleep(secs(40)).await;
    let task = start(&next);
    sleep(secs(11)).await;
    assert_eq!(next.state(), InstanceState::Active);

    next.stop().await;
    task.abort();
    assert_eq!(next.state(), InstanceState::Stopped);
    let _task = start(&last);
    sleep(secs(11)).await;
    assert_eq!(last.state(), InstanceState::Active);
}

#[tokio::test(start_paused = true)]
async fn a_predecessor_that_does_not_react_is_waited_for_until_the_timeout() {
    let mut cloud = Cloud::new();
    cloud.config.handover_timeout = secs(20);
    let (_, task) = cloud.boot("stuck");
    sleep(secs(11)).await;
    task.abort();
    let (new, _task) = cloud.boot("new");
    new.saw_traffic();
    sleep(secs(15)).await;
    assert_eq!(new.state(), InstanceState::Waiting);
    sleep(secs(20)).await;
    assert_eq!(new.state(), InstanceState::Active);
}

#[tokio::test(start_paused = true)]
async fn a_database_outage_delays_the_claim_and_never_makes_the_active_one_yield() {
    let cloud = Cloud::new();
    cloud.down(true);
    let (instance, _task) = cloud.boot("a");
    sleep(secs(60)).await;
    assert_eq!(instance.state(), InstanceState::Starting);
    cloud.down(false);
    sleep(secs(10)).await;
    assert_eq!(instance.state(), InstanceState::Active);
    cloud.down(true);
    sleep(secs(300)).await;
    assert_eq!(instance.state(), InstanceState::Active);
    assert_eq!(cloud.log(), ["a active"]);
}

#[tokio::test(start_paused = true)]
async fn instances_that_keep_displacing_each_other_stop_doing_so() {
    for (limit, last_state) in [(2, InstanceState::Passive), (0, InstanceState::Active)] {
        let mut cloud = Cloud::new();
        cloud.config.churn_max_claims = limit;
        let mut instances = Vec::new();
        for name in ["a", "b", "c"] {
            let (instance, task) = cloud.boot(name);
            instance.saw_traffic();
            sleep(secs(30)).await;
            instances.push((instance, task));
        }
        assert_eq!(instances[2].0.state(), last_state, "limit {limit}");
        let active = instances.iter().filter(|(i, _)| i.state() == InstanceState::Active).count();
        assert_eq!(active, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn services_sharing_a_database_ignore_each_other() {
    let mut cloud = Cloud::new();
    let (first, _a) = cloud.boot("first");
    sleep(secs(11)).await;
    cloud.config.service = "staging".into();
    let (second, _b) = cloud.boot("second");
    sleep(secs(60)).await;
    assert_eq!((first.state(), second.state()), (InstanceState::Active, InstanceState::Active));
}

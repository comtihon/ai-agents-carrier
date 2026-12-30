//! Storage that a process loses at any operation, before or after its effect.

use std::collections::BTreeMap;
use std::future::{pending, Future};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{Run, RunStatus, RunnerWorkspace};
use carrier_core::ports::{KeyValueStore, RunFilter, RunGroup, RunStore, RunSummary};
use carrier_core::{Object, Result, Value};
use carrier_graph::{Checkpoint, Checkpointer, State, StoreError};
use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;

use super::Random;
use crate::world::Ports;

/// What all processes of a case did to its runs.
#[derive(Default)]
pub struct Journal {
    /// Every change of a run's status, by run.
    pub statuses: Mutex<Vec<(String, RunStatus, RunStatus)>>,
    /// Sequence numbers and epochs in the order they were committed, by run.
    pub commits: Mutex<BTreeMap<String, Vec<(u64, String)>>>,
    /// Who holds each run, and how often one was taken from a living process.
    owners: Mutex<BTreeMap<String, CancellationToken>>,
    pub stolen: AtomicU64,
}

/// One process. Once it is dead, nothing it still wanted to do happens.
#[derive(Clone)]
pub struct Life {
    pub name: String,
    pub dead: CancellationToken,
    operations: Arc<AtomicU64>,
    /// The operation it dies at, and whether the storage still executes it.
    end: Arc<Mutex<Option<(u64, bool)>>>,
    /// What it finds when it looks for abandoned runs next: a list it read
    /// before others changed them.
    pub read_before: Arc<Mutex<Option<Vec<RunSummary>>>>,
    random: Arc<Mutex<Random>>,
    journal: Arc<Journal>,
}

impl Life {
    pub fn new(name: &str, seed: u64, journal: Arc<Journal>) -> Self {
        Self {
            name: name.into(),
            dead: CancellationToken::new(),
            operations: Arc::default(),
            end: Arc::default(),
            read_before: Arc::default(),
            random: Arc::new(Mutex::new(Random(seed))),
            journal,
        }
    }

    /// Die `after` operations from now.
    pub fn end_in(&self, after: u64, executed: bool) {
        *self.end.lock().unwrap() = Some((self.operations.load(Ordering::SeqCst) + after, executed));
    }

    /// Returns only while the process lives.
    pub async fn check(&self) {
        if self.dead.is_cancelled() {
            pending::<()>().await;
        }
    }

    async fn operation<T>(&self, operation: impl Future<Output = T>) -> T {
        self.check().await;
        let number = self.operations.fetch_add(1, Ordering::SeqCst);
        let yields = self.random.lock().unwrap().below(3);
        for _ in 0..yields {
            tokio::task::yield_now().await;
        }
        self.check().await;
        let end = *self.end.lock().unwrap();
        let ends = end.filter(|(at, _)| number >= *at);
        if ends.is_some_and(|(_, executed)| !executed) {
            self.dead.cancel();
        }
        self.check().await;
        let result = operation.await;
        if ends.is_some() {
            self.dead.cancel();
        }
        self.check().await;
        result
    }

    pub fn between(self, ports: Ports) -> Ports {
        Ports {
            runs: Arc::new(Faulty(ports.runs, self.clone())),
            checkpoints: Arc::new(Faulty(ports.checkpoints, self.clone())),
            values: Arc::new(Faulty(ports.values, self)),
        }
    }
}

struct Faulty<T: ?Sized>(Arc<T>, Life);

/// Implement a port by passing the listed methods through; the rest is given.
macro_rules! through {
    ($port:ident { $($name:ident($($arg:ident [$($type:tt)*]),*) -> $result:ty;)* } $($rest:tt)*) => {
        #[async_trait]
        impl $port for Faulty<dyn $port> {
            $(async fn $name(&self, $($arg: $($type)*),*) -> $result {
                self.1.operation(self.0.$name($($arg),*)).await
            })*
            $($rest)*
        }
    };
}

through! {
    KeyValueStore {
        get(namespace [&str], key [&str]) -> Result<Option<Value>>;
        set(namespace [&str], key [&str], value [Value], ttl [Option<Duration>]) -> Result<()>;
        set_once(namespace [&str], key [&str], value [Value], ttl [Option<Duration>]) -> Result<bool>;
        take(namespace [&str], key [&str]) -> Result<Option<Value>>;
        delete(namespace [&str], key [&str]) -> Result<bool>;
        keys(namespace [&str]) -> Result<Vec<String>>;
    }
}

through! {
    Checkpointer {
        load(run_id [&str]) -> Result<Option<Checkpoint>, StoreError>;
        save_entry(run_id [&str], node [&str], state [&State]) -> Result<(), StoreError>;
        load_entry(run_id [&str], node [&str]) -> Result<Option<State>, StoreError>;
        delete(run_id [&str]) -> Result<(), StoreError>;
    }

    async fn commit(&self, checkpoint: &Checkpoint) -> Result<(), StoreError> {
        let commit = async {
            self.0.commit(checkpoint).await?;
            let mut commits = self.1.journal.commits.lock().unwrap();
            commits.entry(checkpoint.run_id.clone()).or_default().push((checkpoint.seq, self.1.name.clone()));
            Ok(())
        };
        self.1.operation(commit).await
    }
}

impl Faulty<dyn RunStore> {
    fn moved(&self, id: &str, from: RunStatus, to: RunStatus) {
        if from != to {
            self.1.journal.statuses.lock().unwrap().push((id.to_owned(), from, to));
        }
    }
}

through! {
    RunStore {
        create(run [&Run]) -> Result<()>;
        get(id [&str]) -> Result<Option<Run>>;
        patch(id [&str], fields [Object]) -> Result<()>;
        delete(id [&str]) -> Result<bool>;
        list(filter [&RunFilter]) -> Result<(Vec<RunSummary>, u64)>;
        groups(filter [&RunFilter]) -> Result<(Vec<RunGroup>, u64)>;
        find_by_dedup_key(workflow_id [&str], key [&str]) -> Result<Option<RunSummary>>;
        find_active_by_dedup_prefix(workflow_id [&str], prefix [&str]) -> Result<Option<RunSummary>>;
        find_latest_by_dedup_prefix(workflow_id [&str], prefix [&str]) -> Result<Option<RunSummary>>;
        renew(id [&str], owner [&str], epoch [u64], ttl [Duration]) -> Result<bool>;
        count_recovery(id [&str]) -> Result<u32>;
        add_workspace(id [&str], workspace [&RunnerWorkspace]) -> Result<()>;
        remove_workspaces(id [&str], dirs [&[(String, String)]]) -> Result<()>;
        prune(workflow_id [&str], keep [u32]) -> Result<Vec<String>>;
        unset_state(id [&str], keys [&[String]]) -> Result<()>;
        find_waiting_by_state(key [&str], value [&Value]) -> Result<Option<Run>>;
        count_active_triggered(workflow_id [&str], prefix [&str]) -> Result<u64>;
        finish(id [&str], status [RunStatus], error [Option<&str>]) -> Result<Option<Run>>;
    }

    async fn abandoned(&self, now: DateTime<Utc>, limit: u32) -> Result<Vec<RunSummary>> {
        let before = self.1.read_before.lock().unwrap().take();
        match before {
            Some(runs) => Ok(runs),
            None => self.1.operation(self.0.abandoned(now, limit)).await,
        }
    }

    async fn update_changed(&self, read: &Run, run: &Run) -> Result<()> {
        let update = async {
            self.0.update_changed(read, run).await?;
            self.moved(&run.id, read.status, run.status);
            Ok(())
        };
        self.1.operation(update).await
    }

    async fn transition(&self, id: &str, from: &[RunStatus], to: RunStatus) -> Result<Option<Run>> {
        let transition = async {
            let before = self.0.get(id).await?.map(|run| run.status);
            let moved = self.0.transition(id, from, to).await?;
            if let (Some(before), true) = (before.filter(|status| from.contains(status)), moved.is_some()) {
                self.moved(id, before, to);
            }
            Ok(moved)
        };
        self.1.operation(transition).await
    }

    async fn release(&self, id: &str, owner: &str, epoch: u64, hand_over: bool) -> Result<bool> {
        let release = async {
            let released = self.0.release(id, owner, epoch, hand_over).await?;
            if released {
                self.1.journal.owners.lock().unwrap().remove(id);
            }
            Ok(released)
        };
        self.1.operation(release).await
    }

    async fn claim(&self, id: &str, owner: &str, ttl: Duration, force: bool) -> Result<Option<Run>> {
        let claim = async {
            let claimed = self.0.claim(id, owner, ttl, force).await?;
            if claimed.is_some() {
                let before = self.1.journal.owners.lock().unwrap().insert(id.to_owned(), self.1.dead.clone());
                if before.is_some_and(|dead| !dead.is_cancelled()) {
                    self.1.journal.stolen.fetch_add(1, Ordering::SeqCst);
                }
            }
            Ok(claimed)
        };
        self.1.operation(claim).await
    }
}

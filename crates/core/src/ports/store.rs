use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::stream::BoxStream;

use crate::model::{Document, Run, RunStatus, RunnerWorkspace};
use crate::{Object, Result, Value};

/// Storage of one definition type. One generic implementation per database
/// replaces a hand-written backend per type.
#[async_trait]
pub trait Repository<T: Document>: Send + Sync {
    async fn get(&self, id: &str) -> Result<Option<T>>;
    async fn list(&self) -> Result<Vec<T>>;
    /// Documents whose fields equal those of `filter` (dotted paths allowed).
    async fn find(&self, filter: Object) -> Result<Vec<T>>;
    /// [`crate::Error::Conflict`] when the id is taken.
    async fn insert(&self, item: &T) -> Result<()>;
    /// Replace or create.
    async fn put(&self, item: &T) -> Result<()>;
    /// Replace only while the stored `field` equals `expected`; false otherwise.
    async fn replace_if(&self, item: &T, field: &str, expected: &Value) -> Result<bool>;
    /// Whether it existed.
    async fn delete(&self, id: &str) -> Result<bool>;
}

#[derive(Debug, Clone, Default)]
pub struct RunFilter {
    /// `None` = every workflow.
    pub workflow_ids: Option<Vec<String>>,
    pub exclude_workflow_ids: Vec<String>,
    pub statuses: Vec<RunStatus>,
    pub search: Option<String>,
    pub parent_run_id: Option<String>,
    pub include_jobs: bool,
    pub limit: u32,
    pub offset: u32,
}

/// A run without its heavy fields (state, inputs, outputs, trace).
pub type RunSummary = Run;

#[derive(Debug, Clone)]
pub struct RunGroup {
    pub workflow_id: String,
    pub latest: RunSummary,
    pub counts: BTreeMap<RunStatus, u64>,
    pub total: u64,
}

/// Runs, with the guarantees execution relies on. Ownership fields change only
/// through `claim` / `renew` / `release`; every other write is fenced on the
/// epoch the writer holds.
#[async_trait]
pub trait RunStore: Send + Sync {
    /// [`crate::Error::Conflict`] when `trigger_message_id` or
    /// `pr_head_dedup_key` already started a run of the same workflow.
    async fn create(&self, run: &Run) -> Result<()>;
    async fn get(&self, id: &str) -> Result<Option<Run>>;
    /// Write the whole run except ownership and `runner_workspaces`;
    /// [`crate::Error::Conflict`] when `run.epoch` is outdated.
    async fn update(&self, run: &Run) -> Result<()>;
    /// Set single fields (dotted paths) without touching the others.
    async fn patch(&self, id: &str, fields: Object) -> Result<()>;
    async fn delete(&self, id: &str) -> Result<bool>;

    /// Newest first, with the total count.
    async fn list(&self, filter: &RunFilter) -> Result<(Vec<RunSummary>, u64)>;
    async fn groups(&self, filter: &RunFilter) -> Result<(Vec<RunGroup>, u64)>;
    async fn find_by_dedup_key(&self, workflow_id: &str, key: &str) -> Result<Option<RunSummary>>;
    /// An unfinished run whose dedup key starts with `prefix`.
    async fn find_active_by_dedup_prefix(&self, workflow_id: &str, prefix: &str) -> Result<Option<RunSummary>>;

    /// Atomically move a run from `from` to running; `None` if it is not there
    /// any more. Two concurrent approvals must not both resume it.
    async fn transition(&self, id: &str, from: &[RunStatus], to: RunStatus) -> Result<Option<Run>>;

    /// Take an incomplete run: its epoch goes up, fencing out whoever held it.
    /// `None` when another live lease holds it (unless `force`).
    async fn claim(&self, id: &str, owner: &str, ttl: Duration, force: bool) -> Result<Option<Run>>;
    async fn renew(&self, id: &str, owner: &str, epoch: u64, ttl: Duration) -> Result<bool>;
    /// `hand_over`: let the lease end now but keep the owner, so a peer takes
    /// the run over at once.
    async fn release(&self, id: &str, owner: &str, epoch: u64, hand_over: bool) -> Result<bool>;
    /// Running runs whose lease ran out.
    async fn abandoned(&self, now: DateTime<Utc>, limit: u32) -> Result<Vec<RunSummary>>;
    async fn count_recovery(&self, id: &str) -> Result<u32>;

    async fn add_workspace(&self, id: &str, workspace: &RunnerWorkspace) -> Result<()>;
    async fn remove_workspaces(&self, id: &str, dirs: &[(String, String)]) -> Result<()>;
    /// Delete finished runs of a workflow beyond the newest `keep`; their ids.
    async fn prune(&self, workflow_id: &str, keep: u32) -> Result<Vec<String>>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct Lease {
    pub key: String,
    pub holder: String,
    pub expires_at: DateTime<Utc>,
}

/// Named, expiring, first-come first-served permits shared by all replicas.
/// One mechanism behind schedule claims, concurrency limits and singletons.
#[async_trait]
pub trait LeaseStore: Send + Sync {
    /// Take one of `slots` permits of `key`. Without a free one the holder is
    /// queued (ordered by `since`) and gets `false`; ask again to poll.
    async fn acquire(&self, key: &str, holder: &str, slots: u32, ttl: Duration, since: DateTime<Utc>) -> Result<bool>;
    async fn renew(&self, key: &str, holder: &str, ttl: Duration) -> Result<bool>;
    /// Give the permit back, or leave the queue.
    async fn release(&self, key: &str, holder: &str) -> Result<()>;
    /// Current holders, then the queue in order.
    async fn inspect(&self, key: &str) -> Result<(Vec<Lease>, Vec<Lease>)>;
}

/// Small values by `(namespace, key)`: workflow storage, settings, sealed
/// single-use tokens.
#[async_trait]
pub trait KeyValueStore: Send + Sync {
    async fn get(&self, namespace: &str, key: &str) -> Result<Option<Value>>;
    async fn set(&self, namespace: &str, key: &str, value: Value, ttl: Option<Duration>) -> Result<()>;
    /// Set only if absent; whether it was. The atomic "do this once".
    async fn set_once(&self, namespace: &str, key: &str, value: Value, ttl: Option<Duration>) -> Result<bool>;
    /// Read and delete in one step.
    async fn take(&self, namespace: &str, key: &str) -> Result<Option<Value>>;
    async fn delete(&self, namespace: &str, key: &str) -> Result<bool>;
    async fn keys(&self, namespace: &str) -> Result<Vec<String>>;
}

pub type ByteStream = BoxStream<'static, Result<Vec<u8>>>;

/// Large objects: step outputs, data source streams, workspace archives.
#[async_trait]
pub trait BlobStore: Send + Sync {
    /// Returns the object's URI and its size.
    async fn write(&self, key: &str, content: ByteStream) -> Result<(String, u64)>;
    async fn read(&self, key: &str) -> Result<ByteStream>;
    async fn list(&self, prefix: &str) -> Result<Vec<(String, u64)>>;
    async fn delete_prefix(&self, prefix: &str) -> Result<()>;
    /// Delete objects under `prefix` last written before `before`; how many.
    async fn delete_older(&self, prefix: &str, before: DateTime<Utc>) -> Result<u64>;
}

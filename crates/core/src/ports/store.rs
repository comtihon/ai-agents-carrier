use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::stream::BoxStream;

use crate::model::{Document, Run, RunStatus, RunnerWorkspace};
use crate::{Error, Object, Result, Value};

fn unsupported<T>(operation: &str) -> Result<T> {
    Err(Error::Unavailable(format!("{operation} is not supported by this store")))
}

fn picked(value: &Value, path: &str) -> Value {
    if let Value::Array(all) = value {
        return all.iter().map(|one| picked(one, path)).collect();
    }
    match path.split_once('.') {
        Some((first, rest)) => value.get(first).map_or(Value::Null, |inner| picked(inner, rest)),
        None => value.get(path).cloned().unwrap_or_default(),
    }
}

/// A stored item with the mark of the version that was read.
#[derive(Debug, Clone)]
pub struct Versioned<T> {
    pub item: T,
    /// Meaningful only to the store it came from; never shown to anybody.
    pub version: Value,
}

/// Storage of one definition type. One generic implementation per database
/// replaces a hand-written backend per type.
#[async_trait]
pub trait Repository<T: Document>: Send + Sync {
    async fn get(&self, id: &str) -> Result<Option<T>>;
    async fn list(&self) -> Result<Vec<T>>;
    /// [`Self::list`], which leaves out what cannot be read, or an error when
    /// it would: for deciding what nothing needs any more.
    async fn list_all(&self) -> Result<Vec<T>> {
        unsupported("listing without leaving anything out")
    }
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

    /// [`Self::get`], for a change that must not undo anybody else's: write it
    /// with [`Self::replace_version`].
    async fn get_versioned(&self, id: &str) -> Result<Option<Versioned<T>>> {
        let _ = id;
        unsupported("reading a definition for a safe change")
    }
    /// Replace only while the stored document is the version read; false when
    /// anything wrote it since, whatever it wrote, or it is gone.
    async fn replace_version(&self, item: &T, version: &Value) -> Result<bool> {
        let _ = (item, version);
        unsupported("replacing one version of a definition")
    }

    /// Create `item`, or add its `counters` to those of the stored document,
    /// whose other fields stay. Atomic: no addition is lost to another one.
    /// `counters` name whole numbers at the top level.
    async fn add(&self, item: &T, counters: &[&str]) -> Result<()> {
        let _ = (item, counters);
        unsupported("adding to counters")
    }

    /// A lasting id of the place the definitions are kept in, for what is
    /// remembered about that place elsewhere. `None`: the database itself.
    async fn place(&self) -> Result<Option<String>> {
        Ok(None)
    }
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

/// Runs, with the guarantees execution relies on.
///
/// Several writers change one document at the same time, on any replica, so
/// each writes only the fields it owns and never a document it read earlier:
///
/// | Fields | Owner | Written with |
/// |---|---|---|
/// | `owner_id`, `epoch`, `lease_expires_at`, `heartbeat_at` | the lease | `claim`, `renew`, `release`, `finish` |
/// | `runner_workspaces` | the runner hub | `add_workspace`, `remove_workspaces` |
/// | `state.<key>` for the keys of [`crate::live`] | the working agent, its callbacks and whoever answers it | `patch`, `unset_state` |
/// | `state._slack_ask_context_ts`, `state._slack_ask_context_channel` | the step, or while `state._pending_question` is set the callback that asked | `update_changed`; `patch` |
/// | `dynamic.<step>`; `pause` while it is empty or names that step | the dynamic step, while it runs | `patch` |
/// | `status` from paused or ended to running | whoever continues the run | `transition`, then `claim` |
/// | `recovery_attempts` upwards, `last_recovery_at` | whoever takes the run over | `count_recovery` |
/// | everything else, `trace_data` and `routing_log` included | the execution that holds the epoch | `update_changed` |
///
/// A job run (`kind: job`) has no execution: the dynamic step that started it
/// owns all of it, through `patch` and `finish`. `finish` and a forced `claim`
/// raise the epoch, which fences out the execution; a `patch` is not fenced.
#[async_trait]
pub trait RunStore: Send + Sync {
    /// [`crate::Error::Conflict`] when `trigger_message_id` or
    /// `pr_head_dedup_key` already started a run of the same workflow.
    async fn create(&self, run: &Run) -> Result<()>;
    async fn get(&self, id: &str) -> Result<Option<Run>>;
    /// Write what differs between `read`, the run as it was loaded, and `run`,
    /// in one step: single fields, and single entries of `state`, `step_*`,
    /// `dynamic` and `trace_data`. Never writes ownership or
    /// `runner_workspaces`; [`crate::Error::Conflict`] when `run.epoch` is
    /// outdated, also with nothing to write.
    async fn update_changed(&self, read: &Run, run: &Run) -> Result<()>;
    /// Set single fields (dotted paths) without touching the others.
    async fn patch(&self, id: &str, fields: Object) -> Result<()>;
    async fn delete(&self, id: &str) -> Result<bool>;
    /// A text that changes whenever one of `fields` does, and `None` without
    /// the run: for whoever looks often and reads the run only then. Dotted
    /// paths, which also lead into every entry of a list.
    async fn mark_of(&self, id: &str, fields: &[&str]) -> Result<Option<String>> {
        let Some(run) = self.get(id).await? else { return Ok(None) };
        let run = serde_json::to_value(run).map_err(Error::internal)?;
        let picked: Value = fields.iter().map(|path| picked(&run, path)).collect();
        Ok(Some(picked.to_string()))
    }

    /// Newest first, with the total count.
    async fn list(&self, filter: &RunFilter) -> Result<(Vec<RunSummary>, u64)>;
    async fn groups(&self, filter: &RunFilter) -> Result<(Vec<RunGroup>, u64)>;
    async fn find_by_dedup_key(&self, workflow_id: &str, key: &str) -> Result<Option<RunSummary>>;
    /// An unfinished run whose dedup key starts with `prefix`.
    async fn find_active_by_dedup_prefix(&self, workflow_id: &str, prefix: &str) -> Result<Option<RunSummary>>;
    /// The newest run, finished or not, whose dedup key starts with `prefix`.
    async fn find_latest_by_dedup_prefix(&self, workflow_id: &str, prefix: &str) -> Result<Option<RunSummary>>;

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
    /// Unfinished runs whose lease ran out, and running ones nobody ever
    /// claimed. A paused run has a lease only until its executor lets it go.
    async fn abandoned(&self, now: DateTime<Utc>, limit: u32) -> Result<Vec<RunSummary>>;
    async fn count_recovery(&self, id: &str) -> Result<u32>;

    async fn add_workspace(&self, id: &str, workspace: &RunnerWorkspace) -> Result<()>;
    async fn remove_workspaces(&self, id: &str, dirs: &[(String, String)]) -> Result<()>;
    /// Delete finished runs of a workflow beyond the newest `keep`; their ids.
    async fn prune(&self, workflow_id: &str, keep: u32) -> Result<Vec<String>>;
    /// Delete one run and its jobs, in one step only if it has ended and nobody
    /// holds it: a run that is retried at the same moment stays. What was
    /// deleted, the run first.
    async fn delete_ended(&self, id: &str) -> Result<Vec<String>> {
        let _ = id;
        unsupported("deleting an ended run")
    }

    /// Remove top-level entries of the state in one step. A key is taken
    /// literally: `a.b` names the entry `a.b`, never `b` inside `a`. Absent
    /// keys are ignored; [`crate::Error::NotFound`] when the run is.
    async fn unset_state(&self, id: &str, keys: &[String]) -> Result<()> {
        let _ = (id, keys);
        unsupported("removing state keys")
    }
    /// The newest unfinished run, whatever it waits for, whose top-level state
    /// entry `key` (taken literally) equals the scalar `value`.
    async fn find_waiting_by_state(&self, key: &str, value: &Value) -> Result<Option<Run>> {
        let _ = (key, value);
        unsupported("finding a run by its state")
    }
    /// Unfinished runs whose `trigger_message_id` starts with `prefix`.
    async fn count_active_triggered(&self, workflow_id: &str, prefix: &str) -> Result<u64> {
        let _ = (workflow_id, prefix);
        unsupported("counting triggered runs")
    }
    /// End an unfinished run whoever holds it: its epoch goes up, so the
    /// holder's next write fails, and nobody owns it any more. `error` becomes
    /// `state.error`. `None` when it had already ended or does not exist;
    /// [`crate::Error::Invalid`] when `status` is not a final one.
    async fn finish(&self, id: &str, status: RunStatus, error: Option<&str>) -> Result<Option<Run>> {
        let _ = (id, status, error);
        unsupported("ending a run in one step")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Lease {
    pub key: String,
    pub holder: String,
    pub expires_at: DateTime<Utc>,
}

/// A holder or waiter with what is known about it.
#[derive(Debug, Clone, PartialEq)]
pub struct LeaseInfo {
    pub lease: Lease,
    /// Since when it holds the permit, or waits for one.
    pub since: DateTime<Utc>,
    /// See [`LeaseStore::annotate`].
    pub details: Object,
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

    /// Take a permit even past the limit, leaving the queue: for work that is
    /// already executing and registers again after a restart. Whoever asks with
    /// [`Self::acquire`] then waits until enough permits are free. A permit
    /// already held is renewed.
    async fn acquire_over(&self, key: &str, holder: &str, ttl: Duration) -> Result<()> {
        let _ = (key, holder, ttl);
        unsupported("taking a permit over the limit")
    }
    /// Set `details` (run, step, ...) on the entry of a holder or waiter; other
    /// details stay. They move with it from the queue to the permit and end
    /// with it. [`crate::Error::NotFound`] when it has no live entry.
    async fn annotate(&self, key: &str, holder: &str, details: Object) -> Result<()> {
        let _ = (key, holder, details);
        unsupported("describing a lease")
    }
    /// [`Self::inspect`] with everything known about each entry.
    async fn inspect_detailed(&self, key: &str) -> Result<(Vec<LeaseInfo>, Vec<LeaseInfo>)> {
        let _ = key;
        unsupported("inspecting leases in detail")
    }
    /// Keys starting with `prefix` that have live holders or waiters, sorted.
    async fn keys(&self, prefix: &str) -> Result<Vec<String>> {
        let _ = prefix;
        unsupported("listing lease keys")
    }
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

/// What a signed URL allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignedMethod {
    Get,
    Put,
}

/// Large objects: step outputs, data source streams, workspace archives.
#[async_trait]
pub trait BlobStore: Send + Sync {
    /// Returns the object's URI and its size.
    async fn write(&self, key: &str, content: ByteStream) -> Result<(String, u64)>;
    async fn read(&self, key: &str) -> Result<ByteStream>;
    async fn list(&self, prefix: &str) -> Result<Vec<(String, u64)>>;
    async fn delete_prefix(&self, prefix: &str) -> Result<()>;
    /// Delete objects under `prefix` last written before `before`, except
    /// pinned ones; how many.
    async fn delete_older(&self, prefix: &str, before: DateTime<Utc>) -> Result<u64>;

    /// Keep an object from [`Self::delete_older`] until `until`. Replaces an
    /// earlier pin, so a moment that has passed unpins. Writing the object
    /// again ends the pin. [`crate::Error::NotFound`] when the object is gone.
    async fn pin(&self, key: &str, until: DateTime<Utc>) -> Result<()> {
        let _ = (key, until);
        unsupported("pinning a stored object")
    }
    /// A URL that lets anybody read or write this one object for `ttl` (at most
    /// seven days); `None` where the backend has no such thing. An `Err` means
    /// it has, but carrier may not sign.
    ///
    /// `content_type`: for `Get` the type the object is served with, for `Put`
    /// the `content-type` header the upload must send. Whether the object
    /// exists is not checked.
    async fn signed_url(
        &self,
        key: &str,
        method: SignedMethod,
        ttl: Duration,
        content_type: Option<&str>,
    ) -> Result<Option<String>> {
        let _ = (key, method, ttl, content_type);
        unsupported("signing a URL of a stored object")
    }
    /// [`Self::signed_url`] for reading, which makes a browser save the object
    /// as `filename`. A backend that cannot name files signs a plain URL.
    async fn signed_download_url(
        &self,
        key: &str,
        filename: &str,
        content_type: &str,
        ttl: Duration,
    ) -> Result<Option<String>> {
        let _ = filename;
        self.signed_url(key, SignedMethod::Get, ttl, Some(content_type)).await
    }
}

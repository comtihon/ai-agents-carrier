use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{Run, RunKind, RunStatus, RunnerWorkspace};
use carrier_core::ports::{RunFilter, RunGroup, RunStore, RunSummary};
use carrier_core::{Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use mongodb::bson::{Bson, Document};

use super::{lock, Shared};
use crate::lease_queue::expiry;
use crate::run_changes::Changes;
use crate::run_document::{self as document, to_document, to_run, UNOWNED_GRACE};

/// Runs of one process.
#[derive(Clone)]
pub struct MemoryRunStore {
    runs: Shared<HashMap<String, Run>>,
    unowned_grace: Duration,
}

impl Default for MemoryRunStore {
    fn default() -> Self {
        Self { runs: Shared::default(), unowned_grace: UNOWNED_GRACE }
    }
}

/// `run` as it comes back from storage: masked, in the precision of the database.
fn stored(run: &Run) -> Result<Run> {
    Ok(Run { updated_at: Utc::now(), ..to_run(to_document(run)?)? })
}

fn summary(run: &Run) -> RunSummary {
    Run {
        state: Object::new(),
        step_inputs: Object::new(),
        step_outputs: Object::new(),
        routing_log: Vec::new(),
        trace_data: Object::new(),
        dynamic: Object::new(),
        ..run.clone()
    }
}

fn matches(filter: &RunFilter, run: &Run) -> bool {
    let contains = |search: &str| run.user_request.to_lowercase().contains(&search.to_lowercase());
    (filter.include_jobs || run.kind != RunKind::Job)
        && filter.workflow_ids.as_ref().is_none_or(|ids| ids.contains(&run.graph_id))
        && !filter.exclude_workflow_ids.contains(&run.graph_id)
        && (filter.statuses.is_empty() || filter.statuses.contains(&run.status))
        && filter.parent_run_id.as_ref().is_none_or(|parent| run.parent_run_id.as_ref() == Some(parent))
        && filter.search.as_deref().is_none_or(contains)
}

/// One page; a limit of 0 means everything.
fn page<T>(items: Vec<T>, limit: u32, offset: u32) -> Vec<T> {
    let limit = if limit == 0 { usize::MAX } else { limit as usize };
    items.into_iter().skip(offset as usize).take(limit).collect()
}

fn set_path(document: &mut Document, path: &str, value: Bson) -> Result<()> {
    let Some((first, rest)) = path.split_once('.') else {
        document.insert(path, value);
        return Ok(());
    };
    match document.entry(first.to_owned()).or_insert_with(|| Document::new().into()) {
        Bson::Document(inner) => set_path(inner, rest, value),
        _ => Err(Error::Invalid(format!("'{first}' is not an object, cannot set '{rest}' in it"))),
    }
}

/// The runs `filter` selects, newest first.
fn select(runs: &HashMap<String, Run>, filter: impl Fn(&Run) -> bool) -> Vec<RunSummary> {
    let mut found: Vec<_> = runs.values().filter(|run| filter(run)).map(summary).collect();
    found.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.id.cmp(&a.id)));
    found
}

/// Numbers are equal as in the database: by value, whether 1 or 1.0.
fn equal(a: &Value, b: &Value) -> bool {
    a == b || a.as_f64().is_some_and(|a| b.as_f64() == Some(a))
}

impl MemoryRunStore {
    pub(super) fn with_unowned_grace(self, unowned_grace: Duration) -> Self {
        Self { unowned_grace, ..self }
    }

    fn select(&self, filter: impl Fn(&Run) -> bool) -> Vec<RunSummary> {
        select(&lock(&self.runs), filter)
    }

    /// Change the run if `condition` holds; the whole step is atomic.
    fn change(&self, id: &str, condition: impl Fn(&Run) -> bool, change: impl FnOnce(&mut Run)) -> Option<Run> {
        let mut runs = lock(&self.runs);
        let run = runs.get_mut(id).filter(|run| condition(run))?;
        change(run);
        Some(run.clone())
    }
}

#[async_trait]
impl RunStore for MemoryRunStore {
    async fn create(&self, run: &Run) -> Result<()> {
        let new = stored(run)?;
        let mut runs = lock(&self.runs);
        if runs.contains_key(&run.id) {
            return Err(document::exists(&run.id));
        }
        for key in [|r: &Run| r.trigger_message_id.clone(), |r: &Run| r.pr_head_dedup_key.clone()] {
            if let Some(value) = key(run) {
                if runs.values().any(|r| r.graph_id == run.graph_id && key(r).as_ref() == Some(&value)) {
                    return Err(document::duplicate(run, &value));
                }
            }
        }
        runs.insert(run.id.clone(), new);
        Ok(())
    }

    async fn get(&self, id: &str) -> Result<Option<Run>> {
        Ok(lock(&self.runs).get(id).cloned())
    }

    async fn update_changed(&self, read: &Run, run: &Run) -> Result<()> {
        let changes = Changes::between(read, run)?;
        let mut runs = lock(&self.runs);
        let current = runs.get_mut(&run.id).ok_or_else(|| document::missing(&run.id))?;
        if current.epoch != run.epoch {
            return Err(document::stale(run, current.epoch));
        }
        let mut changed = to_document(current)?;
        changes.apply(&mut changed);
        *current = Run { updated_at: Utc::now(), ..to_run(changed)? };
        Ok(())
    }

    async fn patch(&self, id: &str, fields: Object) -> Result<()> {
        let fields = document::patch_fields(id, fields)?;
        let mut runs = lock(&self.runs);
        let run = runs.get_mut(id).ok_or_else(|| document::missing(id))?;
        let mut changed = to_document(run)?;
        for (path, value) in fields {
            set_path(&mut changed, &path, value)?;
        }
        *run = to_run(changed)?;
        Ok(())
    }

    async fn delete(&self, id: &str) -> Result<bool> {
        Ok(lock(&self.runs).remove(id).is_some())
    }

    async fn list(&self, filter: &RunFilter) -> Result<(Vec<RunSummary>, u64)> {
        let found = self.select(|run| matches(filter, run));
        let total = found.len() as u64;
        Ok((page(found, filter.limit, filter.offset), total))
    }

    async fn groups(&self, filter: &RunFilter) -> Result<(Vec<RunGroup>, u64)> {
        let mut groups: BTreeMap<String, RunGroup> = BTreeMap::new();
        for run in self.select(|run| matches(filter, run)) {
            let status = run.status;
            let group = groups.entry(run.graph_id.clone()).or_insert_with(|| RunGroup {
                workflow_id: run.graph_id.clone(),
                latest: run,
                counts: BTreeMap::new(),
                total: 0,
            });
            *group.counts.entry(status).or_default() += 1;
            group.total += 1;
        }
        let total = groups.len() as u64;
        let mut groups: Vec<_> = groups.into_values().collect();
        groups.sort_by_key(|group| Reverse(group.latest.created_at));
        Ok((page(groups, filter.limit, filter.offset), total))
    }

    async fn find_by_dedup_key(&self, workflow_id: &str, key: &str) -> Result<Option<RunSummary>> {
        let found = self.select(|r| r.graph_id == workflow_id && r.pr_head_dedup_key.as_deref() == Some(key));
        Ok(found.into_iter().next())
    }

    async fn find_active_by_dedup_prefix(&self, workflow_id: &str, prefix: &str) -> Result<Option<RunSummary>> {
        let found = self.select(|run| {
            run.graph_id == workflow_id
                && !run.status.is_terminal()
                && run.pr_head_dedup_key.as_ref().is_some_and(|key| key.starts_with(prefix))
        });
        Ok(found.into_iter().next())
    }

    async fn find_latest_by_dedup_prefix(&self, workflow_id: &str, prefix: &str) -> Result<Option<RunSummary>> {
        let found = self.select(|run| {
            run.graph_id == workflow_id && run.pr_head_dedup_key.as_ref().is_some_and(|key| key.starts_with(prefix))
        });
        Ok(found.into_iter().next())
    }

    async fn transition(&self, id: &str, from: &[RunStatus], to: RunStatus) -> Result<Option<Run>> {
        Ok(self.change(
            id,
            |run| from.contains(&run.status),
            |run| {
                run.status = to;
                run.updated_at = Utc::now();
            },
        ))
    }

    async fn claim(&self, id: &str, owner: &str, ttl: Duration, force: bool) -> Result<Option<Run>> {
        let now = Utc::now();
        let free = |run: &Run| {
            run.owner_id.as_deref().is_none_or(|o| o == owner) || run.lease_expires_at.is_none_or(|at| at < now)
        };
        Ok(self.change(
            id,
            |run| !run.status.is_terminal() && (force || free(run)),
            |run| {
                run.epoch += 1;
                run.owner_id = Some(owner.to_owned());
                run.lease_expires_at = Some(expiry(now, ttl));
                run.heartbeat_at = Some(now);
            },
        ))
    }

    async fn renew(&self, id: &str, owner: &str, epoch: u64, ttl: Duration) -> Result<bool> {
        let now = Utc::now();
        let renewed = self.change(
            id,
            |run| run.owner_id.as_deref() == Some(owner) && run.epoch == epoch,
            |run| {
                run.lease_expires_at = Some(expiry(now, ttl));
                run.heartbeat_at = Some(now);
            },
        );
        Ok(renewed.is_some())
    }

    async fn release(&self, id: &str, owner: &str, epoch: u64, hand_over: bool) -> Result<bool> {
        let released = self.change(
            id,
            |run| run.owner_id.as_deref() == Some(owner) && run.epoch == epoch,
            |run| {
                run.lease_expires_at = hand_over.then(|| Utc::now() - chrono::Duration::seconds(1));
                if !hand_over {
                    run.owner_id = None;
                }
            },
        );
        Ok(released.is_some())
    }

    async fn abandoned(&self, now: DateTime<Utc>, limit: u32) -> Result<Vec<RunSummary>> {
        let unowned = document::unowned_before(now, self.unowned_grace);
        let mut found = self.select(|run| {
            let left = match run.lease_expires_at {
                Some(at) => at < now && !run.status.is_terminal(),
                None => run.updated_at < unowned && run.status == RunStatus::Running,
            };
            run.kind != RunKind::Job && left
        });
        found.sort_by_key(|run| run.updated_at);
        Ok(page(found, limit, 0))
    }

    async fn count_recovery(&self, id: &str) -> Result<u32> {
        let counted = self.change(
            id,
            |_| true,
            |run| {
                run.recovery_attempts += 1;
                run.last_recovery_at = Some(Utc::now());
            },
        );
        counted.map(|run| run.recovery_attempts).ok_or_else(|| document::missing(id))
    }

    async fn add_workspace(&self, id: &str, workspace: &RunnerWorkspace) -> Result<()> {
        let known = |run: &Run| {
            run.runner_workspaces.iter().any(|w| w.runner_id == workspace.runner_id && w.dir == workspace.dir)
        };
        self.change(id, |run| !known(run), |run| run.runner_workspaces.push(workspace.clone()));
        Ok(())
    }

    async fn remove_workspaces(&self, id: &str, dirs: &[(String, String)]) -> Result<()> {
        let gone = |w: &RunnerWorkspace| dirs.iter().any(|(runner, dir)| *runner == w.runner_id && *dir == w.dir);
        self.change(id, |_| true, |run| run.runner_workspaces.retain(|w| !gone(w)));
        Ok(())
    }

    async fn prune(&self, workflow_id: &str, keep: u32) -> Result<Vec<String>> {
        let mut runs = lock(&self.runs);
        let finished =
            select(&runs, |run| run.graph_id == workflow_id && run.kind != RunKind::Job && run.status.is_terminal());
        let mut deleted: Vec<_> = finished.into_iter().skip(keep as usize).map(|run| run.id).collect();
        let is_child = |run: &Run| {
            run.kind == RunKind::Job && run.parent_run_id.as_ref().is_some_and(|parent| deleted.contains(parent))
        };
        let children: Vec<_> = select(&runs, is_child).into_iter().map(|run| run.id).collect();
        deleted.extend(children);
        runs.retain(|id, _| !deleted.contains(id));
        Ok(deleted)
    }

    async fn delete_ended(&self, id: &str) -> Result<Vec<String>> {
        let mut runs = lock(&self.runs);
        let now = Utc::now();
        let ended = |run: &Run| run.status.is_terminal() && run.lease_expires_at.is_none_or(|expires| expires <= now);
        if !runs.get(id).is_some_and(ended) {
            return Ok(Vec::new());
        }
        let is_job = |run: &Run| run.kind == RunKind::Job && run.parent_run_id.as_deref() == Some(id);
        let mut deleted = vec![id.to_owned()];
        deleted.extend(select(&runs, is_job).into_iter().map(|run| run.id));
        runs.retain(|id, _| !deleted.contains(id));
        Ok(deleted)
    }

    async fn unset_state(&self, id: &str, keys: &[String]) -> Result<()> {
        let keys: Vec<_> = keys.iter().map(|key| document::stored_key(key)).collect();
        let changed = self.change(id, |_| true, |run| run.state.retain(|key, _| !keys.contains(key)));
        changed.map(drop).ok_or_else(|| document::missing(id))
    }

    async fn find_waiting_by_state(&self, key: &str, value: &Value) -> Result<Option<Run>> {
        document::check_scalar(key, value)?;
        let key = document::stored_key(key);
        let runs = lock(&self.runs);
        let matching =
            |run: &Run| !run.status.is_terminal() && run.state.get(&key).is_some_and(|stored| equal(stored, value));
        Ok(select(&runs, matching).first().and_then(|newest| runs.get(&newest.id)).cloned())
    }

    async fn count_active_triggered(&self, workflow_id: &str, prefix: &str) -> Result<u64> {
        let triggered = |run: &Run| run.trigger_message_id.as_ref().is_some_and(|id| id.starts_with(prefix));
        let runs = lock(&self.runs);
        let active = runs.values().filter(|r| r.graph_id == workflow_id && !r.status.is_terminal() && triggered(r));
        Ok(active.count() as u64)
    }

    async fn finish(&self, id: &str, status: RunStatus, error: Option<&str>) -> Result<Option<Run>> {
        document::check_final(id, status)?;
        Ok(self.change(
            id,
            |run| !run.status.is_terminal(),
            |run| {
                run.status = status;
                run.epoch += 1;
                run.owner_id = None;
                run.lease_expires_at = None;
                run.updated_at = Utc::now();
                if let Some(error) = error {
                    run.state.insert("error".into(), document::mask_text(error.to_owned()).into());
                }
            },
        ))
    }
}

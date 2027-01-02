use std::collections::{BTreeMap, HashMap};
use std::future::IntoFuture;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{Run, RunStatus, RunnerWorkspace};
use carrier_core::ports::{RunFilter, RunGroup, RunStore, RunSummary};
use carrier_core::{Object, Result, Value};
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use mongodb::bson::{doc, Bson, Document};
use mongodb::options::{ReturnDocument, UpdateModifications};
use mongodb::{Collection, Cursor};

use super::error::{duplicate_key, fault};
use super::row::Row;
use super::MongoStore;
use crate::codec::{date_from, encode, encode_value, Unrepresentable};
use crate::indexes::{collections, UNIQUE_PR_HEAD, UNIQUE_TRIGGER};
use crate::lease_queue::expiry;
use crate::run_changes::Changes;
use crate::run_document::{self as document, to_run, to_runs, HEAVY, WORKSPACES};

/// Runs in `graph_runs`.
#[derive(Clone)]
pub struct MongoRunStore {
    runs: Collection<Row>,
    unowned_grace: Duration,
}

fn what(id: &str) -> String {
    format!("run '{id}'")
}

fn read(row: Row) -> Result<Run> {
    to_run(row.0)
}

async fn read_all(cursor: Cursor<Row>) -> Result<Vec<Run>> {
    Ok(to_runs(cursor.map_ok(Document::from).try_collect::<Vec<_>>().await.map_err(fault("runs"))?))
}

fn names(statuses: impl IntoIterator<Item = RunStatus>) -> Result<Vec<Bson>> {
    statuses.into_iter().map(|s| encode(&s, Unrepresentable::Reject)).collect()
}

/// Runs written before epochs existed have none, which counts as 0.
fn at_epoch(epoch: u64) -> Result<Bson> {
    match epoch {
        0 => Ok(doc! {"$in": [0, null]}.into()),
        epoch => encode(&epoch, Unrepresentable::Reject),
    }
}

fn starts_with(prefix: &str) -> Document {
    doc! {"$regex": format!("^{}", regex::escape(prefix))}
}

fn light() -> Document {
    HEAVY.iter().map(|field| ((*field).to_owned(), Bson::Int32(0))).collect()
}

fn to_filter(filter: &RunFilter) -> Result<Document> {
    let mut query = Document::new();
    if !filter.include_jobs {
        query.insert("kind", doc! {"$ne": "job"});
    }
    let mut workflow = Document::new();
    if let Some(ids) = &filter.workflow_ids {
        workflow.insert("$in", ids.clone());
    }
    if !filter.exclude_workflow_ids.is_empty() {
        workflow.insert("$nin", filter.exclude_workflow_ids.clone());
    }
    if !workflow.is_empty() {
        query.insert("graph_id", workflow);
    }
    if !filter.statuses.is_empty() {
        query.insert("status", doc! {"$in": names(filter.statuses.iter().copied())?});
    }
    if let Some(parent) = &filter.parent_run_id {
        query.insert("parent_run_id", parent);
    }
    if let Some(search) = filter.search.as_deref().filter(|s| !s.is_empty()) {
        query.insert("user_request", doc! {"$regex": regex::escape(search), "$options": "i"});
    }
    Ok(query)
}

impl MongoRunStore {
    pub(super) fn new(store: &MongoStore) -> Self {
        Self { runs: store.collection(collections::RUNS), unowned_grace: store.unowned_grace }
    }

    async fn summaries(&self, filter: Document) -> Result<Vec<RunSummary>> {
        let cursor = self.runs.find(filter).projection(light()).await.map_err(fault("runs"))?;
        read_all(cursor).await
    }

    async fn change(&self, id: &str, filter: Document, update: Document) -> Result<Option<Run>> {
        let found = self.runs.find_one_and_update(filter, update).return_document(ReturnDocument::After).await;
        found.map_err(fault(&what(id)))?.map(read).transpose()
    }

    /// Whether `filter` matched the run.
    async fn write(&self, id: &str, filter: Document, update: impl Into<UpdateModifications>) -> Result<bool> {
        let result = self.runs.update_one(filter, update).await.map_err(fault(&what(id)))?;
        Ok(result.matched_count == 1)
    }

    /// Write only while the run is at the epoch it was loaded at.
    async fn write_fenced(&self, run: &Run, update: impl Into<UpdateModifications>) -> Result<()> {
        let fence = doc! {"_id": &run.id, "epoch": at_epoch(run.epoch)?};
        if self.write(&run.id, fence, update).await? {
            return Ok(());
        }
        let stored = self.runs.find_one(doc! {"_id": &run.id}).projection(doc! {"epoch": 1}).await;
        match stored.map_err(fault(&what(&run.id)))? {
            Some(Row(stored)) => {
                let epoch = stored.get("epoch").and_then(|e| e.as_i64().or(e.as_i32().map(i64::from)));
                Err(document::stale(run, epoch.and_then(|e| u64::try_from(e).ok()).unwrap_or_default()))
            }
            None => Err(document::missing(&run.id)),
        }
    }

    fn held(id: &str, owner: &str, epoch: u64) -> Result<Document> {
        Ok(doc! {"_id": id, "owner_id": owner, "epoch": at_epoch(epoch)?})
    }
}

#[async_trait]
impl RunStore for MongoRunStore {
    async fn create(&self, run: &Run) -> Result<()> {
        let mut new = document::to_document(run)?;
        new.insert("updated_at", date_from(Utc::now()));
        let error = match self.runs.insert_one(Row(new)).await {
            Ok(_) => return Ok(()),
            Err(error) => error,
        };
        let key = match duplicate_key(&error) {
            Some(message) if message.contains(UNIQUE_TRIGGER) => &run.trigger_message_id,
            Some(message) if message.contains(UNIQUE_PR_HEAD) => &run.pr_head_dedup_key,
            Some(_) => return Err(document::exists(&run.id)),
            None => return Err(fault(&what(&run.id))(error)),
        };
        Err(document::duplicate(run, key.as_deref().unwrap_or_default()))
    }

    async fn get(&self, id: &str) -> Result<Option<Run>> {
        let found = self.runs.find_one(doc! {"_id": id}).await.map_err(fault(&what(id)))?;
        found.map(read).transpose()
    }

    async fn update_changed(&self, read: &Run, run: &Run) -> Result<()> {
        let changes = Changes::between(read, run)?.with("updated_at", date_from(Utc::now()));
        self.write_fenced(run, changes.into_update()).await
    }

    async fn patch(&self, id: &str, fields: Object) -> Result<()> {
        let fields: Document = document::patch_fields(id, fields)?.into_iter().collect();
        if fields.is_empty() || self.write(id, doc! {"_id": id}, doc! {"$set": fields}).await? {
            return Ok(());
        }
        Err(document::missing(id))
    }

    async fn delete(&self, id: &str) -> Result<bool> {
        let result = self.runs.delete_one(doc! {"_id": id}).await.map_err(fault(&what(id)))?;
        Ok(result.deleted_count == 1)
    }

    async fn mark_of(&self, id: &str, fields: &[&str]) -> Result<Option<String>> {
        let only: Document = fields.iter().map(|field| ((*field).to_owned(), Bson::Int32(1))).collect();
        let found = self.runs.find_one(doc! {"_id": id}).projection(only).await.map_err(fault(&what(id)))?;
        Ok(found.map(|Row(found)| found.to_string()))
    }

    async fn list(&self, filter: &RunFilter) -> Result<(Vec<RunSummary>, u64)> {
        let query = to_filter(filter)?;
        let page = self
            .runs
            .find(query.clone())
            .projection(light())
            .sort(doc! {"created_at": -1})
            .skip(filter.offset.into())
            .limit(filter.limit.into());
        let count = self.runs.count_documents(query);
        let (cursor, total) = futures::try_join!(page.into_future(), count.into_future()).map_err(fault("runs"))?;
        Ok((read_all(cursor).await?, total))
    }

    async fn groups(&self, filter: &RunFilter) -> Result<(Vec<RunGroup>, u64)> {
        let mut page = vec![doc! {"$skip": i64::from(filter.offset)}];
        if filter.limit > 0 {
            page.push(doc! {"$limit": i64::from(filter.limit)});
        }
        // Grouping by status first needs no sort of whole documents: the
        // newest run is the maximum of (created_at, id).
        let pipeline = [
            doc! {"$match": to_filter(filter)?},
            doc! {"$group": {
                "_id": {"workflow": "$graph_id", "status": "$status"},
                "count": {"$sum": 1},
                "latest": {"$max": {"at": "$created_at", "id": "$_id"}},
            }},
            doc! {"$group": {
                "_id": "$_id.workflow",
                "counts": {"$push": {"status": "$_id.status", "count": "$count"}},
                "latest": {"$max": "$latest"},
            }},
            doc! {"$sort": {"latest.at": -1, "_id": 1}},
            doc! {"$facet": {"page": page, "total": [{"$count": "groups"}]}},
        ];
        let cursor = self.runs.aggregate(pipeline).allow_disk_use(true).await.map_err(fault("run groups"))?;
        let results: Vec<Document> = cursor.try_collect().await.map_err(fault("run groups"))?;
        let Some(result) = results.into_iter().next() else { return Ok((Vec::new(), 0)) };
        let total: Totals = document_of(result)?;

        let ids: Vec<_> = total.page.iter().map(|group| group.latest.id.clone()).collect();
        let latest = self.summaries(doc! {"_id": {"$in": ids}}).await?;
        let mut latest: HashMap<_, _> = latest.into_iter().map(|run| (run.id.clone(), run)).collect();
        // A run deleted between the two queries takes its group along.
        let groups = total.page.into_iter().filter_map(|group| {
            let counts: BTreeMap<_, _> = group.counts.into_iter().map(|c| (c.status, c.count)).collect();
            let latest = latest.remove(&group.latest.id)?;
            Some(RunGroup { workflow_id: latest.graph_id.clone(), latest, total: counts.values().sum(), counts })
        });
        Ok((groups.collect(), total.total.first().map_or(0, |t| t.groups)))
    }

    async fn find_by_dedup_key(&self, workflow_id: &str, key: &str) -> Result<Option<RunSummary>> {
        let filter = doc! {"graph_id": workflow_id, "pr_head_dedup_key": key};
        Ok(self.summaries(filter).await?.into_iter().next())
    }

    async fn find_active_by_dedup_prefix(&self, workflow_id: &str, prefix: &str) -> Result<Option<RunSummary>> {
        let filter = doc! {
            "graph_id": workflow_id,
            "pr_head_dedup_key": starts_with(prefix),
            "status": {"$in": names(RunStatus::INCOMPLETE)?},
        };
        Ok(self.summaries(filter).await?.into_iter().next())
    }

    async fn find_latest_by_dedup_prefix(&self, workflow_id: &str, prefix: &str) -> Result<Option<RunSummary>> {
        let filter = doc! {"graph_id": workflow_id, "pr_head_dedup_key": starts_with(prefix)};
        let newest = doc! {"created_at": -1, "_id": -1};
        let found = self.runs.find_one(filter).projection(light()).sort(newest).await;
        found.map_err(fault("runs"))?.map(read).transpose()
    }

    async fn transition(&self, id: &str, from: &[RunStatus], to: RunStatus) -> Result<Option<Run>> {
        let filter = doc! {"_id": id, "status": {"$in": names(from.iter().copied())?}};
        let status = encode(&to, Unrepresentable::Reject)?;
        self.change(id, filter, doc! {"$set": {"status": status, "updated_at": date_from(Utc::now())}}).await
    }

    async fn claim(&self, id: &str, owner: &str, ttl: Duration, force: bool) -> Result<Option<Run>> {
        let now = Utc::now();
        let mut filter = doc! {"_id": id, "status": {"$in": names(RunStatus::INCOMPLETE)?}};
        if !force {
            filter.insert(
                "$or",
                vec![
                    doc! {"owner_id": {"$in": [null, owner]}},
                    doc! {"lease_expires_at": null},
                    doc! {"lease_expires_at": {"$lt": date_from(now)}},
                ],
            );
        }
        let lease = doc! {
            "owner_id": owner, "lease_expires_at": date_from(expiry(now, ttl)), "heartbeat_at": date_from(now),
        };
        self.change(id, filter, doc! {"$inc": {"epoch": 1}, "$set": lease}).await
    }

    async fn renew(&self, id: &str, owner: &str, epoch: u64, ttl: Duration) -> Result<bool> {
        let now = Utc::now();
        let lease = doc! {"lease_expires_at": date_from(expiry(now, ttl)), "heartbeat_at": date_from(now)};
        self.write(id, Self::held(id, owner, epoch)?, doc! {"$set": lease}).await
    }

    async fn release(&self, id: &str, owner: &str, epoch: u64, hand_over: bool) -> Result<bool> {
        let lease = if hand_over {
            doc! {"lease_expires_at": date_from(Utc::now() - chrono::Duration::seconds(1))}
        } else {
            doc! {"owner_id": null, "lease_expires_at": null}
        };
        self.write(id, Self::held(id, owner, epoch)?, doc! {"$set": lease}).await
    }

    async fn abandoned(&self, now: DateTime<Utc>, limit: u32) -> Result<Vec<RunSummary>> {
        let unowned = document::unowned_before(now, self.unowned_grace);
        let filter = doc! {
            // Attempts of dynamic jobs are closed with their parent.
            "kind": {"$ne": "job"},
            "$or": [
                {"status": {"$in": names(RunStatus::INCOMPLETE)?}, "lease_expires_at": {"$lt": date_from(now)}},
                {"status": "running", "lease_expires_at": null, "updated_at": {"$lt": date_from(unowned)}},
            ],
        };
        let found = self.runs.find(filter).projection(light()).sort(doc! {"updated_at": 1}).limit(limit.into()).await;
        read_all(found.map_err(fault("runs"))?).await
    }

    async fn count_recovery(&self, id: &str) -> Result<u32> {
        let update = doc! {"$inc": {"recovery_attempts": 1}, "$set": {"last_recovery_at": date_from(Utc::now())}};
        let found = self
            .runs
            .find_one_and_update(doc! {"_id": id}, update)
            .projection(light())
            .return_document(ReturnDocument::After)
            .await
            .map_err(fault(&what(id)))?;
        match found {
            Some(row) => Ok(read(row)?.recovery_attempts),
            None => Err(document::missing(id)),
        }
    }

    async fn add_workspace(&self, id: &str, workspace: &RunnerWorkspace) -> Result<()> {
        let same = doc! {"runner_id": &workspace.runner_id, "dir": &workspace.dir};
        let new = doc! {"_id": id, WORKSPACES: {"$not": {"$elemMatch": same}}};
        let entry = encode(workspace, Unrepresentable::Reject)?;
        self.write(id, new, doc! {"$push": {WORKSPACES: entry}}).await?;
        Ok(())
    }

    async fn remove_workspaces(&self, id: &str, dirs: &[(String, String)]) -> Result<()> {
        if dirs.is_empty() {
            return Ok(());
        }
        let dirs: Vec<_> = dirs.iter().map(|(runner, dir)| doc! {"runner_id": runner, "dir": dir}).collect();
        self.write(id, doc! {"_id": id}, doc! {"$pull": {WORKSPACES: {"$or": dirs}}}).await?;
        Ok(())
    }

    async fn prune(&self, workflow_id: &str, keep: u32) -> Result<Vec<String>> {
        let what = format!("old runs of workflow '{workflow_id}'");
        let finished = doc! {"$nin": names(RunStatus::INCOMPLETE)?};
        let only_id = doc! {"_id": 1};
        let filter = doc! {"graph_id": workflow_id, "kind": {"$ne": "job"}, "status": finished.clone()};
        let old = self.runs.find(filter).projection(only_id.clone()).sort(doc! {"created_at": -1}).skip(keep.into());
        let old: Vec<Row> = old.await.map_err(fault(&what))?.try_collect().await.map_err(fault(&what))?;
        let mut deleted = Vec::new();
        for id in old.iter().filter_map(|row| row.0.get_str("_id").ok()) {
            // A run retried meanwhile is not finished any more and stays.
            let filter = doc! {"_id": id, "status": finished.clone()};
            if self.runs.delete_one(filter).await.map_err(fault(&what))?.deleted_count == 1 {
                deleted.push(id.to_owned());
            }
        }
        let jobs = doc! {"kind": "job", "parent_run_id": {"$in": deleted.clone()}};
        let children = self.runs.find(jobs.clone()).projection(only_id).await.map_err(fault(&what))?;
        let children: Vec<Row> = children.try_collect().await.map_err(fault(&what))?;
        self.runs.delete_many(jobs).await.map_err(fault(&what))?;
        deleted.extend(children.iter().filter_map(|row| row.0.get_str("_id").ok()).map(str::to_owned));
        Ok(deleted)
    }

    async fn delete_ended(&self, id: &str) -> Result<Vec<String>> {
        // Also true of a run without the field.
        let free = doc! {"$not": {"$gt": date_from(Utc::now())}};
        let ended = doc! {"_id": id, "status": {"$nin": names(RunStatus::INCOMPLETE)?}, "lease_expires_at": free};
        if self.runs.delete_one(ended).await.map_err(fault(&what(id)))?.deleted_count == 0 {
            return Ok(Vec::new());
        }
        let jobs = doc! {"kind": "job", "parent_run_id": id};
        let children = self.runs.find(jobs.clone()).projection(doc! {"_id": 1}).await.map_err(fault(&what(id)))?;
        let children: Vec<Row> = children.try_collect().await.map_err(fault(&what(id)))?;
        self.runs.delete_many(jobs).await.map_err(fault(&what(id)))?;
        let children = children.iter().filter_map(|row| row.0.get_str("_id").ok()).map(str::to_owned);
        Ok(std::iter::once(id.to_owned()).chain(children).collect())
    }

    async fn unset_state(&self, id: &str, keys: &[String]) -> Result<()> {
        if self.write(id, doc! {"_id": id}, Changes::unset_state(keys).into_update()).await? {
            return Ok(());
        }
        Err(document::missing(id))
    }

    async fn find_waiting_by_state(&self, key: &str, value: &Value) -> Result<Option<Run>> {
        document::check_scalar(key, value)?;
        let key = document::stored_key(key);
        let value = encode_value(value)?;
        let entry = doc! {"$getField": {"field": {"$literal": &key}, "input": "$state"}};
        let mut filter = doc! {
            "status": {"$in": names(RunStatus::INCOMPLETE)?},
            "$expr": {"$eq": [entry, {"$literal": value.clone()}]},
        };
        if !key.is_empty() && !key.contains('.') && !key.starts_with('$') {
            // Matches a little more than the expression, but can use an index.
            filter.insert(format!("state.{key}"), doc! {"$eq": value});
        }
        let found = self.runs.find_one(filter).sort(doc! {"created_at": -1, "_id": -1}).await;
        found.map_err(fault("runs"))?.map(read).transpose()
    }

    async fn count_active_triggered(&self, workflow_id: &str, prefix: &str) -> Result<u64> {
        let filter = doc! {
            "graph_id": workflow_id,
            "trigger_message_id": starts_with(prefix),
            "status": {"$in": names(RunStatus::INCOMPLETE)?},
        };
        self.runs.count_documents(filter).await.map_err(fault("runs"))
    }

    async fn finish(&self, id: &str, status: RunStatus, error: Option<&str>) -> Result<Option<Run>> {
        document::check_final(id, status)?;
        let mut fields = doc! {
            "status": encode(&status, Unrepresentable::Reject)?,
            "owner_id": null,
            "lease_expires_at": null,
            "updated_at": date_from(Utc::now()),
        };
        if let Some(error) = error {
            fields.insert("state.error", document::mask_text(error.to_owned()));
        }
        let unfinished = doc! {"_id": id, "status": {"$in": names(RunStatus::INCOMPLETE)?}};
        self.change(id, unfinished, doc! {"$inc": {"epoch": 1}, "$set": fields}).await
    }
}

/// The result of the pipeline in [`MongoRunStore::groups`].
#[derive(serde::Deserialize)]
struct Totals {
    page: Vec<GroupRow>,
    total: Vec<GroupTotal>,
}

#[derive(serde::Deserialize)]
struct GroupRow {
    latest: Latest,
    counts: Vec<StatusCount>,
}

#[derive(serde::Deserialize)]
struct Latest {
    id: String,
}

#[derive(serde::Deserialize)]
struct StatusCount {
    status: RunStatus,
    count: u64,
}

#[derive(serde::Deserialize)]
struct GroupTotal {
    groups: u64,
}

fn document_of<T: serde::de::DeserializeOwned>(document: Document) -> Result<T> {
    crate::codec::from_document(document).map_err(|e| carrier_core::Error::Internal(format!("run groups: {e}")))
}

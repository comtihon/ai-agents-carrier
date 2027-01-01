use async_trait::async_trait;
use carrier_graph::{Checkpoint, Checkpointer, State, StoreError};
use mongodb::bson::spec::BinarySubtype;
use mongodb::bson::{doc, Binary, Bson, DateTime, Document};
use mongodb::error::Error as MongoError;
use mongodb::Collection;
use serde::de::DeserializeOwned;

use super::error::{duplicate_key, fault, too_large};
use super::row::Row;
use super::state_values::StateValues;
use super::MongoStore;
use crate::indexes::collections;

/// MongoDB's limit less room for the other fields.
const MAX_BYTES: usize = 16 * 1024 * 1024 - 16 * 1024;

/// Checkpoints of the engine, one document per run, and the state each node
/// started from. The values of the states are kept apart, see [`StateValues`].
///
/// All are stored as JSON text in a binary field rather than as BSON: keys
/// with dots or `$`, 64-bit unsigned integers and the difference between `1`
/// and `1.0` all come back exactly as the engine wrote them.
#[derive(Clone)]
pub struct MongoCheckpointer {
    checkpoints: Collection<Row>,
    entries: Collection<Row>,
    values: StateValues,
}

pub(super) fn backend(what: &str) -> impl Fn(MongoError) -> StoreError + '_ {
    move |error| StoreError::Backend(fault(what)(error).to_string())
}

/// JSON text as it is stored.
pub(super) fn pack(what: &str, bytes: Vec<u8>) -> Result<Bson, StoreError> {
    if bytes.len() > MAX_BYTES {
        return Err(StoreError::Backend(too_large(what, Some(bytes.len())).to_string()));
    }
    Ok(Bson::Binary(Binary { subtype: BinarySubtype::Generic, bytes }))
}

pub(super) fn unpack<T: DeserializeOwned>(what: &str, document: &Document) -> Result<T, StoreError> {
    let corrupt = |e: &dyn std::fmt::Display| StoreError::Backend(format!("{what} cannot be read: {e}"));
    let bytes = document.get_binary_generic("data").map_err(|e| corrupt(&e))?;
    serde_json::from_slice(bytes).map_err(|e| corrupt(&e))
}

fn pack_json<T: serde::Serialize>(what: &str, value: &T) -> Result<Bson, StoreError> {
    pack(what, serde_json::to_vec(value).map_err(|e| StoreError::Backend(format!("{what}: {e}")))?)
}

fn describe(run_id: &str) -> String {
    format!("the checkpoint of run '{run_id}'")
}

fn describe_entry(run_id: &str, node: &str) -> String {
    format!("the state of run '{run_id}' before step '{node}'")
}

impl MongoCheckpointer {
    pub(super) fn new(store: &MongoStore) -> Self {
        Self {
            checkpoints: store.collection(collections::CHECKPOINTS),
            entries: store.collection(collections::CHECKPOINT_ENTRIES),
            values: StateValues::new(store),
        }
    }

    async fn stale(&self, run_id: &str) -> StoreError {
        let stored = self.checkpoints.find_one(doc! {"_id": run_id}).projection(doc! {"seq": 1}).await;
        match stored {
            Ok(document) => {
                let seq = document.and_then(|row| row.0.get_i64("seq").ok()).and_then(|s| u64::try_from(s).ok());
                StoreError::Stale { run_id: run_id.to_owned(), seq: seq.unwrap_or_default() }
            }
            Err(e) => backend(&describe(run_id))(e),
        }
    }
}

#[async_trait]
impl Checkpointer for MongoCheckpointer {
    async fn load(&self, run_id: &str) -> Result<Option<Checkpoint>, StoreError> {
        let what = describe(run_id);
        let found = self.checkpoints.find_one(doc! {"_id": run_id}).await.map_err(backend(&what))?;
        let Some(Row(document)) = found else { return Ok(None) };
        let mut checkpoint: Checkpoint = unpack(&what, &document)?;
        checkpoint.state = self.values.load(&what, run_id, checkpoint.state).await?;
        Ok(Some(checkpoint))
    }

    async fn commit(&self, checkpoint: &Checkpoint) -> Result<(), StoreError> {
        let run_id = checkpoint.run_id.as_str();
        let what = describe(run_id);
        let seq = i64::try_from(checkpoint.seq).map_err(|e| StoreError::Backend(format!("{what}: {e}")))?;
        let outlined = Checkpoint {
            run_id: run_id.to_owned(),
            seq: checkpoint.seq,
            state: self.values.save(&what, run_id, &checkpoint.state).await?,
            tokens: checkpoint.tokens.clone(),
            visits: checkpoint.visits.clone(),
            cancelled: checkpoint.cancelled.clone(),
            tolerated: checkpoint.tolerated.clone(),
            next_id: checkpoint.next_id,
            updated_at: checkpoint.updated_at,
        };
        if checkpoint.tokens.is_empty() {
            self.values.forget(run_id);
        }
        let data = pack_json(&what, &outlined)?;
        let document = Row(doc! {"_id": run_id, "seq": seq, "updated_at": DateTime::now(), "data": data});
        if seq == 1 {
            return match self.checkpoints.insert_one(document).await {
                Ok(_) => Ok(()),
                Err(e) if duplicate_key(&e).is_some() => Err(self.stale(run_id).await),
                Err(e) => Err(backend(&what)(e)),
            };
        }
        let previous = doc! {"_id": run_id, "seq": seq - 1};
        let result = self.checkpoints.replace_one(previous, document).await.map_err(backend(&what))?;
        if result.matched_count == 1 {
            Ok(())
        } else {
            Err(self.stale(run_id).await)
        }
    }

    async fn save_entry(&self, run_id: &str, node: &str, state: &State) -> Result<(), StoreError> {
        let what = describe_entry(run_id, node);
        // A compound id: no pair of run and node can be confused with another.
        let id = doc! {"run_id": run_id, "node": node};
        let data = pack_json(&what, &self.values.save(&what, run_id, state).await?)?;
        let document = Row(doc! {"_id": id.clone(), "run_id": run_id, "updated_at": DateTime::now(), "data": data});
        let replace = || self.entries.replace_one(doc! {"_id": id.clone()}, &document).upsert(true);
        let result = match replace().await {
            // Two first writes raced on the insert; the document exists now.
            Err(e) if duplicate_key(&e).is_some() => replace().await,
            result => result,
        };
        result.map_err(backend(&what))?;
        Ok(())
    }

    async fn load_entry(&self, run_id: &str, node: &str) -> Result<Option<State>, StoreError> {
        let what = describe_entry(run_id, node);
        let id = doc! {"run_id": run_id, "node": node};
        let found = self.entries.find_one(doc! {"_id": id}).await.map_err(backend(&what))?;
        let Some(Row(document)) = found else { return Ok(None) };
        self.values.load(&what, run_id, unpack(&what, &document)?).await.map(Some)
    }

    async fn delete(&self, run_id: &str) -> Result<(), StoreError> {
        let what = describe(run_id);
        self.checkpoints.delete_one(doc! {"_id": run_id}).await.map_err(backend(&what))?;
        self.entries.delete_many(doc! {"run_id": run_id}).await.map_err(backend(&what))?;
        self.values.delete(&what, run_id).await?;
        Ok(())
    }
}

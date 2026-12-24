use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use carrier_graph::{State, StoreError};
use mongodb::bson::{doc, DateTime};
use mongodb::Collection;
use serde_json::{json, Value};

use super::checkpoints::{backend, pack, unpack};
use super::error::only_duplicate_keys;
use super::row::Row;
use super::MongoStore;
use crate::indexes::collections;

/// A value whose JSON is not longer than this stays where it is used.
const INLINE_BYTES: usize = 48;
/// Bytes of the SHA-256 that name a value within its run.
const NAME_BYTES: usize = 16;
/// Runs whose stored values are remembered; forgetting one only means that its
/// values are sent again.
const MAX_KNOWN_RUNS: usize = 500;

/// The values of run states, each stored once per run under its hash.
///
/// A state is written several times per step and grows with every step, but a
/// step changes few of its values. A checkpoint therefore holds an outline:
/// for each key `[value]` if it is small, else the name of the value.
#[derive(Clone)]
pub(super) struct StateValues {
    values: Collection<Row>,
    known: Arc<Mutex<HashMap<String, HashSet<String>>>>,
}

impl StateValues {
    pub(super) fn new(store: &MongoStore) -> Self {
        Self { values: store.collection(collections::CHECKPOINT_VALUES), known: Arc::default() }
    }

    /// Store what is new in `state` and return its outline.
    pub(super) async fn save(&self, what: &str, run_id: &str, state: &State) -> Result<State, StoreError> {
        let mut outline = State::new();
        let mut new = HashMap::new();
        for (key, value) in state {
            let text = serde_json::to_vec(value).map_err(|e| StoreError::Backend(format!("{what}: {e}")))?;
            if text.len() <= INLINE_BYTES {
                outline.insert(key.clone(), json!([value]));
                continue;
            }
            let name = URL_SAFE_NO_PAD.encode(&carrier_net::jws::sha256(&text)[..NAME_BYTES]);
            if !new.contains_key(&name) && !self.is_known(run_id, &name) {
                let id = doc! {"run_id": run_id, "name": name.as_str()};
                let data = pack(what, text)?;
                new.insert(
                    name.clone(),
                    Row(doc! {"_id": id, "run_id": run_id, "created_at": DateTime::now(), "data": data}),
                );
            }
            outline.insert(key.clone(), name.into());
        }
        if new.is_empty() {
            return Ok(outline);
        }
        let (names, documents): (Vec<String>, Vec<Row>) = new.into_iter().unzip();
        match self.values.insert_many(documents).ordered(false).await {
            // Another process or an earlier attempt stored the same values.
            Err(e) if !only_duplicate_keys(&e) => return Err(backend(what)(e)),
            _ => {}
        }
        let mut known = self.known();
        if known.len() >= MAX_KNOWN_RUNS && !known.contains_key(run_id) {
            known.clear();
        }
        known.entry(run_id.to_owned()).or_default().extend(names);
        Ok(outline)
    }

    /// The state `outline` stands for.
    pub(super) async fn load(&self, what: &str, run_id: &str, outline: State) -> Result<State, StoreError> {
        let names: HashSet<&str> = outline.values().filter_map(Value::as_str).collect();
        let ids: Vec<_> = names.into_iter().map(|name| doc! {"run_id": run_id, "name": name}).collect();
        let mut stored = HashMap::new();
        if !ids.is_empty() {
            let mut found = self.values.find(doc! {"_id": {"$in": ids}}).await.map_err(backend(what))?;
            while found.advance().await.map_err(backend(what))? {
                let Row(document) = found.deserialize_current().map_err(backend(what))?;
                let name = document.get_document("_id").and_then(|id| id.get_str("name")).unwrap_or_default();
                stored.insert(name.to_owned(), unpack::<Value>(what, &document)?);
            }
        }
        let value = |entry: Value| match entry {
            Value::Array(mut inline) => inline.pop(),
            Value::String(name) => stored.get(&name).cloned(),
            _ => None,
        };
        let resolved = outline.into_iter().map(|(key, entry)| {
            let found = value(entry);
            found
                .map(|v| (key.clone(), v))
                .ok_or_else(|| StoreError::Backend(format!("{what} cannot be read: the value of '{key}' is missing")))
        });
        resolved.collect()
    }

    pub(super) async fn delete(&self, what: &str, run_id: &str) -> Result<(), StoreError> {
        self.forget(run_id);
        self.values.delete_many(doc! {"run_id": run_id}).await.map_err(backend(what))?;
        Ok(())
    }

    /// Stop remembering which values of a run are stored.
    pub(super) fn forget(&self, run_id: &str) {
        self.known().remove(run_id);
    }

    fn is_known(&self, run_id: &str, name: &str) -> bool {
        self.known().get(run_id).is_some_and(|names| names.contains(name))
    }

    fn known(&self) -> MutexGuard<'_, HashMap<String, HashSet<String>>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

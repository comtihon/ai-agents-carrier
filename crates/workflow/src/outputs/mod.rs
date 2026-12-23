//! Step outputs live in the blob store; state carries references.
//!
//! Without this a run document holds every output several times and outgrows
//! the database's document limit. Steps never see a reference: the compiler's
//! step wrapper resolves what a step reads before it runs and stores what it
//! wrote afterwards. Values no bigger than their own reference stay in state
//! too, which keeps flags and ids readable for conditions and clients.

mod cache;
mod reads;
mod reference;

use std::collections::BTreeMap;
use std::sync::Arc;

use carrier_core::ports::BlobStore;
use carrier_core::{Error, Object, Result, Value};
use chrono::Utc;
use futures::{stream, StreamExt, TryStreamExt};

use cache::FileCache;
pub use reads::{input_snapshot, named_keys, Reads};
pub use reference::{Origin, OutputRef};

#[derive(Debug, Clone, Copy)]
pub struct OutputLimits {
    /// Values whose JSON text is at most this long also stay in state.
    pub inline_bytes: usize,
    /// Most bytes of stored outputs one step may load; 0 = no limit.
    pub resolve_bytes: u64,
    /// Size of the in-process cache of output files.
    pub cache_bytes: usize,
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self { inline_bytes: 256, resolve_bytes: 32 << 20, cache_bytes: 32 << 20 }
    }
}

/// Writes step outputs and reads them back.
pub struct StepOutputs {
    blobs: Arc<dyn BlobStore>,
    limits: OutputLimits,
    cache: FileCache,
}

impl StepOutputs {
    pub fn new(blobs: Arc<dyn BlobStore>, limits: OutputLimits) -> Self {
        Self { blobs, limits, cache: FileCache::new(limits.cache_bytes) }
    }

    /// Store the outputs in `update`; large ones are replaced by references.
    pub async fn offload(&self, origin: Origin<'_>, mut update: Object) -> Result<Object> {
        let outputs = update.iter().filter(|(k, v)| reference::offloadable(k, v));
        let values: Object = outputs.map(|(k, v)| (k.clone(), v.clone())).collect();
        if values.is_empty() {
            return Ok(update);
        }
        let key = reference::object_key(origin, &values);
        let file: Arc<str> = reference::render(origin, &values, Utc::now()).into();
        let content = stream::iter([Ok(file.as_bytes().to_vec())]).boxed();
        let (uri, _) = self.blobs.write(&key, content).await?;
        self.cache.put(&key, file);
        for (field, value) in &values {
            let text = reference::encode(value);
            if text.len() > self.limits.inline_bytes {
                update.insert(field.clone(), OutputRef::new(&uri, &key, field, value, &text).to_state());
            }
        }
        Ok(update)
    }

    /// `state` with the references behind the keys in `reads` resolved.
    /// Refuses to load more than [`OutputLimits::resolve_bytes`].
    pub async fn resolve(&self, step_id: &str, state: &Object, reads: &Reads) -> Result<Object> {
        let mut resolved = state.clone();
        let wanted: Vec<(&String, OutputRef)> = state
            .iter()
            .filter(|(key, _)| reads.contains(key))
            .filter_map(|(key, value)| Some((key, OutputRef::of(value)?)))
            .collect();
        self.check_size(step_id, &wanted)?;
        let mut files: BTreeMap<&str, Object> = BTreeMap::new();
        for (key, reference) in &wanted {
            if !files.contains_key(reference.key.as_str()) {
                files.insert(&reference.key, reference::parse(&self.file(&reference.key).await?)?);
            }
            let value = files.get(reference.key.as_str()).and_then(|values| values.get(&reference.field));
            let value = value.ok_or_else(|| {
                let OutputRef { key: file, field, .. } = reference;
                Error::Internal(format!(
                    "stored step output '{file}' has no value for '{field}' (needed by step '{step_id}' as state key '{key}')"
                ))
            })?;
            resolved.insert((*key).clone(), value.clone());
        }
        Ok(resolved)
    }

    fn check_size(&self, step_id: &str, wanted: &[(&String, OutputRef)]) -> Result<()> {
        let cap = self.limits.resolve_bytes;
        let total: u64 = wanted.iter().map(|(_, r)| r.bytes).sum();
        if cap == 0 || total <= cap {
            return Ok(());
        }
        let mut largest: Vec<_> = wanted.iter().map(|(key, r)| (r.bytes, key)).collect();
        largest.sort_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
        let listing: Vec<String> = largest.iter().take(5).map(|(bytes, key)| format!("{key} ({bytes} B)")).collect();
        Err(Error::Invalid(format!(
            "step '{step_id}' would load {total} bytes of stored step outputs into memory, over the {cap}-byte \
             STEP_INPUT_HYDRATE_MAX_BYTES cap. Largest: {}. Reduce what earlier steps return (e.g. return ids, or keep \
             data in a data_source stream and read it with `stream:`) or raise the cap.",
            listing.join(", ")
        )))
    }

    /// One referenced value.
    pub async fn value(&self, reference: &OutputRef) -> Result<Value> {
        let OutputRef { key, field, .. } = reference;
        let mut values = reference::parse(&self.file(key).await?)?;
        values
            .remove(field)
            .ok_or_else(|| Error::Internal(format!("stored step output '{key}' has no value for '{field}'")))
    }

    /// Resolve references for a response, spending at most `budget` bytes over
    /// all calls that share it. What does not fit or cannot be read stays a
    /// reference, with a `download_url` when `link` builds one.
    pub async fn for_display(
        &self,
        values: Object,
        budget: &mut u64,
        link: &(dyn Fn(&OutputRef) -> Option<String> + Send + Sync),
    ) -> Object {
        let mut shown = Object::new();
        for (key, value) in values {
            let Some(reference) = OutputRef::of(&value) else {
                shown.insert(key, value);
                continue;
            };
            if reference.bytes <= *budget {
                if let Ok(resolved) = self.value(&reference).await {
                    *budget -= reference.bytes;
                    shown.insert(key, resolved);
                    continue;
                }
            }
            let mut stub = value;
            if let (Some(fields), Some(url)) = (stub.as_object_mut(), link(&reference)) {
                fields.insert("download_url".into(), url.into());
            }
            shown.insert(key, stub);
        }
        shown
    }

    pub(crate) async fn delete_run(&self, run_id: &str) -> Result<()> {
        self.blobs.delete_prefix(&reference::run_prefix(run_id)).await
    }

    async fn file(&self, key: &str) -> Result<Arc<str>> {
        if let Some(file) = self.cache.get(key) {
            return Ok(file);
        }
        let unreadable = |e: Error| match e {
            Error::Unavailable(e) => Error::Unavailable(format!("stored step output '{key}' could not be read: {e}")),
            e => Error::Internal(format!("stored step output '{key}' could not be read: {e}")),
        };
        let chunks: Vec<Vec<u8>> =
            self.blobs.read(key).await.map_err(unreadable)?.try_collect().await.map_err(unreadable)?;
        let file: Arc<str> = String::from_utf8(chunks.concat())
            .map_err(|e| Error::Internal(format!("stored step output '{key}' is not text: {e}")))?
            .into();
        self.cache.put(key, Arc::clone(&file));
        Ok(file)
    }
}

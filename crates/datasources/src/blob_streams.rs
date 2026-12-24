//! Data source results as objects of the blob store: `ds_<id>.jsonl`, one JSON
//! document per line.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use futures::{stream, StreamExt};

use carrier_core::model::DataRef;
use carrier_core::ports::{
    BlobStore, ByteStream, DataStreams, MaintenanceJob, RecordStream, StreamOrigin, StreamRetention,
};
use carrier_core::{json, Error, Object, Result, Value};

use crate::model::DEFAULT_MAX_RESULT_BYTES;
use crate::sample::shrink;

const PREFIX: &str = "ds_";
const DATA: &str = ".jsonl";
/// Longer retentions mean this one: the end of a pin must be a date that can
/// be written down.
const LONGEST: Duration = Duration::from_secs(100 * 365 * 86_400);
const CONTENT_TYPE: &str = "application/x-ndjson";
/// How long a download URL works.
const URL_TTL: Duration = Duration::from_secs(15 * 60);

/// Records and characters per string a reference carries along.
const PREVIEW_ITEMS: usize = 3;
const PREVIEW_CHARS: usize = 200;

/// Records are handed to the store in pieces of about this size.
const PIECE: usize = 64 * 1024;

/// [`DataStreams`] on any [`BlobStore`], whose pins keep what people may
/// download.
#[derive(Clone)]
pub struct BlobStreams {
    blobs: Arc<dyn BlobStore>,
    pinned_for: Duration,
}

#[derive(Default)]
struct Tally {
    items: u64,
    bytes: u64,
    truncated: bool,
    preview: Vec<Value>,
}

impl Tally {
    /// Append one record to `piece`; false when it does not fit any more.
    fn add(&mut self, record: &Value, max: u64, piece: &mut Vec<u8>) -> Result<bool> {
        let before = piece.len();
        serde_json::to_writer(&mut *piece, record).map_err(Error::internal)?;
        piece.push(b'\n');
        let size = (piece.len() - before) as u64;
        if self.bytes + size > max {
            piece.truncate(before);
            self.truncated = true;
            return Ok(false);
        }
        self.bytes += size;
        self.items += 1;
        if self.preview.len() < PREVIEW_ITEMS {
            self.preview.push(shrink(record, PREVIEW_ITEMS, PREVIEW_CHARS));
        }
        Ok(true)
    }
}

/// `records` as JSON lines, counted in `tally`, up to `max` bytes.
fn encode(records: RecordStream, tally: Arc<Mutex<Tally>>, max: u64) -> ByteStream {
    let start = Some(records);
    stream::try_unfold(start, move |state| {
        let tally = Arc::clone(&tally);
        async move {
            let Some(mut records) = state else { return Ok(None) };
            let mut piece = Vec::new();
            while piece.len() < PIECE {
                let Some(record) = records.next().await else { return Ok(Some((piece, None))) };
                let record = record?;
                if !tally.lock().unwrap_or_else(PoisonError::into_inner).add(&record, max, &mut piece)? {
                    return Ok(Some((piece, None)));
                }
            }
            Ok(Some((piece, Some(records))))
        }
    })
    .boxed()
}

/// The object of a stream. References come back from run state, so an id that
/// was not made here must not name anything else in the store.
fn key(id: &str) -> Result<String> {
    let made_here = id.strip_prefix(PREFIX).is_some_and(|rest| {
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    });
    if !made_here {
        return Err(Error::Invalid(format!("invalid stream id {id:?}")));
    }
    Ok(format!("{id}{DATA}"))
}

fn gone(id: &str) -> Error {
    Error::NotFound(format!(
        "data stream '{id}' is gone: it was swept after its retention, or was on a disk that did not survive a \
         restart. Re-run the data source step that produced it."
    ))
}

impl BlobStreams {
    /// `retention` must be the one [`StreamSweep`] gets.
    pub fn new(blobs: Arc<dyn BlobStore>, retention: StreamRetention) -> Self {
        Self { blobs, pinned_for: retention.pinned }
    }
}

fn span(age: Duration) -> TimeDelta {
    TimeDelta::from_std(age.min(LONGEST)).unwrap_or_default()
}

/// An object that is gone, in terms of the stream it held.
fn of_stream(id: &str) -> impl Fn(Error) -> Error + '_ {
    move |error| match error {
        Error::NotFound(_) => gone(id),
        error => error,
    }
}

#[async_trait]
impl DataStreams for BlobStreams {
    async fn write(&self, origin: StreamOrigin, records: RecordStream) -> Result<DataRef> {
        let id = format!("{PREFIX}{}", uuid::Uuid::new_v4().simple());
        let max = origin.max_bytes.unwrap_or(DEFAULT_MAX_RESULT_BYTES.unsigned_abs());
        let tally = Arc::new(Mutex::new(Tally::default()));
        self.blobs.write(&key(&id)?, encode(records, Arc::clone(&tally), max)).await?;
        let tally = std::mem::take(&mut *tally.lock().unwrap_or_else(PoisonError::into_inner));
        let mut reference: DataRef = serde_json::from_value(json!({ "id": id })).map_err(Error::internal)?;
        reference.shape = origin.shape;
        reference.items = tally.items;
        reference.bytes = tally.bytes;
        reference.truncated = tally.truncated;
        reference.source_id = origin.source_id;
        reference.operation = origin.operation;
        reference.preview = tally.preview;
        Ok(reference)
    }

    async fn read(&self, reference: &DataRef) -> Result<ByteStream> {
        self.blobs.read(&key(&reference.id)?).await.map_err(of_stream(&reference.id))
    }

    async fn pin(&self, reference: &DataRef) -> Result<()> {
        self.blobs.pin(&key(&reference.id)?, Utc::now() + span(self.pinned_for)).await.map_err(of_stream(&reference.id))
    }

    async fn unpin(&self, reference: &DataRef) -> Result<()> {
        match self.blobs.pin(&key(&reference.id)?, Utc::now()).await {
            Err(Error::NotFound(_)) => Ok(()),
            result => result,
        }
    }

    async fn signed_url(&self, reference: &DataRef, filename: &str) -> Result<Option<String>> {
        let key = key(&reference.id)?;
        let url = self.blobs.signed_download_url(&key, filename, CONTENT_TYPE, URL_TTL).await?;
        // The storage would answer the client with an error of its own.
        if url.is_some() && self.blobs.list(&key).await?.is_empty() {
            return Err(gone(&reference.id));
        }
        Ok(url)
    }
}

/// Deletes results past the ordinary retention, except pinned ones; started by
/// the system workflow that names it.
pub struct StreamSweep {
    blobs: Arc<dyn BlobStore>,
    ordinary: Duration,
}

impl StreamSweep {
    pub fn new(blobs: Arc<dyn BlobStore>, retention: StreamRetention) -> Self {
        Self { blobs, ordinary: retention.ordinary }
    }
}

#[async_trait]
impl MaintenanceJob for StreamSweep {
    fn name(&self) -> &'static str {
        "streams.sweep"
    }

    fn description(&self) -> &'static str {
        "Delete stored data source results past their retention."
    }

    async fn run(&self, _params: Object) -> Result<Value> {
        let deleted = self.blobs.delete_older(PREFIX, Utc::now() - span(self.ordinary)).await?;
        Ok(json!({ "deleted": deleted }))
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::model::DataShape;
    use carrier_core::ports::SignedMethod;
    use carrier_store::blob::DirectoryBlobStore;
    use carrier_store::memory::MemoryBlobStore;
    use chrono::DateTime;
    use futures::TryStreamExt;

    use super::*;

    const DAY: Duration = Duration::from_secs(86_400);

    fn retention(ordinary: Duration, pinned: Duration) -> StreamRetention {
        StreamRetention { ordinary, pinned }
    }

    fn store() -> (Arc<MemoryBlobStore>, BlobStreams) {
        let blobs = Arc::new(MemoryBlobStore::default());
        (blobs.clone(), BlobStreams::new(blobs, retention(DAY, DAY)))
    }

    fn records(items: Vec<Value>) -> RecordStream {
        stream::iter(items.into_iter().map(Ok)).boxed()
    }

    fn origin(max_bytes: Option<u64>) -> StreamOrigin {
        StreamOrigin { source_id: "crm".into(), operation: "list".into(), shape: DataShape::List, max_bytes }
    }

    async fn text(streams: &BlobStreams, reference: &DataRef) -> String {
        let content = streams.read(reference).await.unwrap().try_concat().await.unwrap();
        String::from_utf8(content).unwrap()
    }

    #[tokio::test]
    async fn records_become_json_lines_and_a_small_reference() {
        let (_, streams) = store();
        let rows = (0..5).map(|n| json!({"n": n, "text": "é".repeat(300)})).collect();
        let reference = streams.write(origin(None), records(rows)).await.unwrap();
        let stored = text(&streams, &reference).await;
        assert_eq!(stored.lines().count(), 5);
        assert_eq!((reference.items, reference.bytes, reference.truncated), (5, stored.len() as u64, false));
        assert_eq!(reference.preview.len(), 3);
        assert_eq!(reference.preview[0]["text"].as_str().unwrap().chars().count(), 201);
        let state = reference.to_state();
        assert_eq!(
            (&state["__stream__"], &state["shape"], &state["source_id"]),
            (&json!(1), &json!("list"), &json!("crm"))
        );
        assert!(reference.id.starts_with("ds_") && DataRef::of(&state).is_some());
    }

    #[tokio::test]
    async fn the_ceiling_leaves_a_whole_number_of_records() {
        let (_, streams) = store();
        let reference = streams.write(origin(Some(5)), records(vec![json!(1), json!(22), json!(3)])).await.unwrap();
        assert_eq!(text(&streams, &reference).await, "1\n22\n");
        assert_eq!((reference.items, reference.bytes, reference.truncated), (2, 5, true));
    }

    #[tokio::test]
    async fn a_failed_fetch_leaves_nothing_behind() {
        let (blobs, streams) = store();
        let broken = stream::iter([Ok(json!(1)), Err(Error::Upstream("page 2".into()))]).boxed();
        assert!(matches!(streams.write(origin(None), broken).await, Err(Error::Upstream(_))));
        assert!(blobs.list("").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_altered_reference_names_nothing_else() {
        let (blobs, streams) = store();
        blobs.write("runs/r.jsonl", records(vec![]).map(|_| Ok(Vec::new())).boxed()).await.unwrap();
        let mut reference = streams.write(origin(None), records(vec![json!(1)])).await.unwrap();
        for id in ["runs/r", "ds_../runs/r", "", "ds_"] {
            reference.id = id.into();
            assert!(matches!(streams.read(&reference).await, Err(Error::Invalid(_))), "{id}");
        }
    }

    #[tokio::test]
    async fn pinned_streams_outlive_the_ordinary_retention() {
        let (blobs, streams) = store();
        let sweep = StreamSweep::new(blobs.clone(), retention(Duration::ZERO, DAY));
        let write = async |n: u32| streams.write(origin(None), records(vec![json!(n)])).await.unwrap();
        let (kept, swept, ended, freed) = (write(1).await, write(2).await, write(3).await, write(4).await);
        streams.pin(&kept).await.unwrap();
        BlobStreams::new(blobs.clone(), retention(DAY, Duration::ZERO)).pin(&ended).await.unwrap();
        streams.pin(&freed).await.unwrap();
        streams.unpin(&freed).await.unwrap();
        streams.unpin(&freed).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;

        let patient = StreamSweep::new(blobs.clone(), StreamRetention::default());
        assert_eq!(patient.run(Object::new()).await.unwrap(), json!({"deleted": 0}));
        assert_eq!(sweep.run(Object::new()).await.unwrap(), json!({"deleted": 3}));
        assert!(matches!(streams.read(&swept).await, Err(Error::NotFound(m)) if m.contains("is gone")));
        assert!(matches!(streams.pin(&swept).await, Err(Error::NotFound(m)) if m.contains("is gone")));
        streams.unpin(&swept).await.unwrap();
        assert_eq!(text(&streams, &kept).await, "1\n");
    }

    #[tokio::test]
    async fn a_pin_may_last_for_ever() {
        let (blobs, _) = store();
        let streams = BlobStreams::new(blobs.clone(), retention(Duration::ZERO, Duration::MAX));
        let kept = streams.write(origin(None), records(vec![json!(1)])).await.unwrap();
        streams.pin(&kept).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        let sweep = StreamSweep::new(blobs, retention(Duration::ZERO, Duration::MAX));
        assert_eq!(sweep.run(Object::new()).await.unwrap(), json!({"deleted": 0}));
    }

    #[tokio::test]
    async fn a_pin_file_of_carrier_1_counts() {
        let directory = tempfile::tempdir().unwrap();
        let blobs = Arc::new(DirectoryBlobStore::new(directory.path()));
        let streams = BlobStreams::new(blobs.clone(), StreamRetention::default());
        let kept = streams.write(origin(None), records(vec![json!(1)])).await.unwrap();
        let swept = streams.write(origin(None), records(vec![json!(2)])).await.unwrap();
        std::fs::write(directory.path().join(format!("{}.pin", kept.id)), "").unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let sweep = StreamSweep::new(blobs, retention(Duration::ZERO, DAY));
        assert_eq!(sweep.run(Object::new()).await.unwrap(), json!({"deleted": 1}));
        assert_eq!(text(&streams, &kept).await, "1\n");
        assert!(streams.read(&swept).await.is_err());
    }

    /// Signs whatever it is asked to, as object storage does.
    struct Signing(MemoryBlobStore);

    #[async_trait]
    impl BlobStore for Signing {
        async fn write(&self, key: &str, content: ByteStream) -> Result<(String, u64)> {
            self.0.write(key, content).await
        }
        async fn read(&self, key: &str) -> Result<ByteStream> {
            self.0.read(key).await
        }
        async fn list(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
            self.0.list(prefix).await
        }
        async fn delete_prefix(&self, prefix: &str) -> Result<()> {
            self.0.delete_prefix(prefix).await
        }
        async fn delete_older(&self, prefix: &str, before: DateTime<Utc>) -> Result<u64> {
            self.0.delete_older(prefix, before).await
        }
        async fn signed_url(&self, key: &str, _: SignedMethod, _: Duration, _: Option<&str>) -> Result<Option<String>> {
            Ok(Some(format!("https://plain/{key}")))
        }
        async fn signed_download_url(&self, key: &str, name: &str, kind: &str, _: Duration) -> Result<Option<String>> {
            Ok(Some(format!("https://signed/{key}?name={name}&type={kind}")))
        }
    }

    #[tokio::test]
    async fn object_storage_signs_downloads_of_what_is_there() {
        let blobs = Arc::new(Signing(MemoryBlobStore::default()));
        let streams = BlobStreams::new(blobs.clone(), StreamRetention::default());
        let reference = streams.write(origin(None), records(vec![json!(1)])).await.unwrap();
        let url = streams.signed_url(&reference, "crm.jsonl").await.unwrap().unwrap();
        assert_eq!(url, format!("https://signed/{}.jsonl?name=crm.jsonl&type=application/x-ndjson", reference.id));
        blobs.delete_prefix("ds_").await.unwrap();
        assert!(matches!(streams.signed_url(&reference, "a").await, Err(Error::NotFound(m)) if m.contains("is gone")));

        let (_, unsigned) = store();
        let reference = unsigned.write(origin(None), records(vec![json!(1)])).await.unwrap();
        assert_eq!(unsigned.signed_url(&reference, "a").await.unwrap(), None);
    }
}

use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;

use super::ByteStream;
use crate::model::{DataRef, DataShape};
use crate::{Result, Value};

/// Records in the order they are written.
pub type RecordStream = BoxStream<'static, Result<Value>>;

/// Where new records come from, for the reference that will name them.
#[derive(Debug, Clone, Default)]
pub struct StreamOrigin {
    pub source_id: String,
    pub operation: String,
    pub shape: DataShape,
    /// Stop after this many bytes and mark the reference truncated; `None` =
    /// the deployment's ceiling.
    pub max_bytes: Option<u64>,
}

/// How long results are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamRetention {
    /// `STREAM_TTL_SECONDS`: long enough to get from one step to the next.
    pub ordinary: Duration,
    /// `DATA_ARTIFACT_TTL_SECONDS`: for what a person may download later,
    /// counted from when it was pinned.
    pub pinned: Duration,
}

impl Default for StreamRetention {
    fn default() -> Self {
        Self { ordinary: Duration::from_secs(6 * 3600), pinned: Duration::from_secs(7 * 24 * 3600) }
    }
}

/// Data source results on the blob store, addressed by [`DataRef`].
#[async_trait]
pub trait DataStreams: Send + Sync {
    /// Store records as JSON lines, one at a time. Nothing is left behind when
    /// a record is an `Err`.
    async fn write(&self, origin: StreamOrigin, records: RecordStream) -> Result<DataRef>;
    /// The stored JSON lines. [`crate::Error::NotFound`] when they were swept.
    async fn read(&self, reference: &DataRef) -> Result<ByteStream>;
    /// Keep a stream for the longer retention of downloads. `NotFound` when it
    /// is already gone. Idempotent.
    async fn pin(&self, reference: &DataRef) -> Result<()>;
    /// Return a stream to the ordinary retention. Idempotent.
    async fn unpin(&self, reference: &DataRef) -> Result<()>;
    /// A time-limited URL of the stored JSON lines, where the storage can sign
    /// one. `NotFound` when they were swept; any other `Err` means that it
    /// cannot be signed now, and [`Self::read`] may still work.
    async fn signed_url(&self, reference: &DataRef, filename: &str) -> Result<Option<String>> {
        let _ = (reference, filename);
        Ok(None)
    }
}

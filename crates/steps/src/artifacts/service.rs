use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::{DataRef, DataShape, Run};
use carrier_core::ports::{DataStreams, Repository, RunListener, StreamOrigin, StreamRetention};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::TimeDelta;
use futures::{stream, StreamExt};
use uuid::Uuid;

use super::download::{self, Download};
use super::model::{ArtifactFormat, ArtifactOrigin, DataArtifact};

/// How a client gets a file.
pub enum Delivery {
    /// Fetch it from the object storage; the bytes do not pass carrier.
    Redirect(String),
    Stream(Download),
}

/// Records, lists and serves the downloadable data of runs. Everything is
/// looked up through a run the caller may read, never by a stream id alone.
pub struct DataArtifacts {
    artifacts: Arc<dyn Repository<DataArtifact>>,
    streams: Arc<dyn DataStreams>,
    retention: StreamRetention,
}

/// Which execution of a `data` step names the data.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Capture<'a> {
    pub run_id: &'a str,
    pub step_id: &'a str,
    pub visit: u32,
}

impl DataArtifacts {
    /// `retention` must be the one `streams` keeps to.
    pub fn new(
        artifacts: Arc<dyn Repository<DataArtifact>>,
        streams: Arc<dyn DataStreams>,
        retention: StreamRetention,
    ) -> Self {
        Self { artifacts, streams, retention }
    }

    /// Offer `value` under `name`. A data source result stays where it is and
    /// is pinned; anything else is written to a stream of its own.
    pub(crate) async fn capture(
        &self,
        at: Capture<'_>,
        name: &str,
        format: ArtifactFormat,
        value: &Value,
    ) -> Result<DataArtifact> {
        let existing = DataRef::of(value);
        let is_list = existing.as_ref().map_or(value.is_array(), |r| r.shape == DataShape::List);
        if format == ArtifactFormat::Csv && !is_list {
            return Err(Error::Invalid(format!(
                "selection '{name}' asks for csv, but the data behind it is a single document, not a list of records. \
                 csv needs rows; use format: json for a document."
            )));
        }
        let reference = match existing {
            Some(reference) => reference,
            None => self.write(name, value).await?,
        };
        // Pinned first, so an entry never outlives its bytes.
        self.streams.pin(&reference).await?;
        // A step that runs again after a crash replaces its own entry; another
        // pass of a loop adds one.
        let seed = format!("{}/{}/{}/{name}", at.run_id, at.step_id, at.visit);
        let id = Uuid::new_v5(&Uuid::NAMESPACE_URL, seed.as_bytes()).simple().to_string();
        let id = format!("art_{}", &id[..12]);
        let keep = TimeDelta::from_std(self.retention.pinned).unwrap_or_default();
        let artifact = DataArtifact::curated(id, (at.run_id, at.step_id), name, format, &reference, keep);
        self.artifacts.put(&artifact).await?;
        Ok(artifact)
    }

    async fn write(&self, name: &str, value: &Value) -> Result<DataRef> {
        let (shape, records) = match value {
            Value::Array(items) => (DataShape::List, items.clone()),
            document => (DataShape::Value, vec![document.clone()]),
        };
        let origin = StreamOrigin { operation: name.to_owned(), shape, ..StreamOrigin::default() };
        self.streams.write(origin, stream::iter(records.into_iter().map(Ok)).boxed()).await
    }

    /// What `run` offers, newest first: the data somebody chose to export, and
    /// with `include_results` every other data source result in its state.
    pub async fn list(&self, run: &Run, include_results: bool) -> Result<Vec<DataArtifact>> {
        let mut listed = self.of_run(&run.id).await?;
        listed.sort_by_key(|artifact| std::cmp::Reverse(artifact.created_at));
        if include_results {
            let exported: HashSet<String> = listed.iter().map(|a| a.stream_id.clone()).collect();
            let mut results = self.results(run);
            results.retain(|artifact| !exported.contains(&artifact.stream_id));
            results.sort_by_key(|artifact| std::cmp::Reverse(artifact.created_at));
            listed.extend(results);
        }
        Ok(listed)
    }

    /// `GET /runs/{id}/data`.
    pub async fn manifest(&self, run: &Run, include_results: bool) -> Result<Value> {
        let mut entries = Vec::new();
        for artifact in self.list(run, include_results).await? {
            // An expired artifact is still listed, with its expiry.
            let signed = self.signed_url(&artifact).await.unwrap_or_default();
            entries.push(artifact.manifest_entry(signed));
        }
        Ok(json!({ "run_id": run.id, "artifacts": entries }))
    }

    /// One artifact of `run`, of either origin.
    pub async fn find(&self, run: &Run, id: &str) -> Result<Option<DataArtifact>> {
        let stored = self.artifacts.get(id).await?.filter(|artifact| artifact.run_id == run.id);
        Ok(stored.or_else(|| self.results(run).into_iter().find(|artifact| artifact.id == id)))
    }

    /// Serve an artifact. [`Error::NotFound`] means that its bytes are gone
    /// (410); [`Error::Conflict`] that they do not fit its format.
    pub async fn deliver(&self, artifact: &DataArtifact) -> Result<Delivery> {
        Ok(match self.signed_url(artifact).await? {
            Some(url) => Delivery::Redirect(url),
            None => Delivery::Stream(download::open(&*self.streams, artifact).await?),
        })
    }

    /// The bytes of an artifact, wherever they are, for a caller that cannot
    /// follow a redirect. Errors as from [`Self::deliver`].
    pub async fn open(&self, artifact: &DataArtifact) -> Result<Download> {
        download::open(&*self.streams, artifact).await
    }

    /// Object storage serves the stored form only. Where it cannot sign,
    /// carrier serves the bytes itself.
    async fn signed_url(&self, artifact: &DataArtifact) -> Result<Option<String>> {
        if artifact.format != ArtifactFormat::Jsonl {
            return Ok(None);
        }
        match self.streams.signed_url(&artifact.reference(), &artifact.filename()).await {
            Err(error) if !matches!(error, Error::NotFound(_)) => {
                tracing::warn!(artifact = artifact.id, %error, "cannot sign a download URL, serving the bytes instead");
                Ok(None)
            }
            signed => signed,
        }
    }

    fn results(&self, run: &Run) -> Vec<DataArtifact> {
        let keep = TimeDelta::from_std(self.retention.ordinary).unwrap_or_default();
        let results = DataRef::all_in(&run.state);
        results.iter().map(|(key, reference)| DataArtifact::of_result(&run.id, key, reference, keep)).collect()
    }

    async fn of_run(&self, run_id: &str) -> Result<Vec<DataArtifact>> {
        self.artifacts.find(Object::from_iter([("run_id".to_owned(), json!(run_id))])).await
    }
}

/// Streams of a deleted run return to the ordinary retention.
#[async_trait]
impl RunListener for DataArtifacts {
    async fn ended(&self, _: &Run) -> Result<()> {
        Ok(())
    }

    async fn deleted(&self, run: &Run) -> Result<()> {
        for artifact in self.of_run(&run.id).await? {
            if artifact.origin == ArtifactOrigin::DataNode {
                if let Err(error) = self.streams.unpin(&artifact.reference()).await {
                    tracing::debug!(stream = artifact.stream_id, %error, "cannot unpin a stream");
                }
            }
            self.artifacts.delete(&artifact.id).await?;
        }
        Ok(())
    }
}

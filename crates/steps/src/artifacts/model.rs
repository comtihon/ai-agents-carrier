use carrier_core::model::{DataRef, DataShape, Document};
use carrier_core::{json, Value};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactFormat {
    /// The stored form, served byte for byte.
    #[default]
    Jsonl,
    Json,
    Csv,
}

impl ArtifactFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Jsonl => "jsonl",
            Self::Json => "json",
            Self::Csv => "csv",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Jsonl => "application/x-ndjson",
            Self::Json => "application/json",
            Self::Csv => "text/csv; charset=utf-8",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactOrigin {
    /// Named by a `data` step; its stream is pinned.
    #[default]
    DataNode,
    /// Found in the run's state; gone with the ordinary retention.
    Datasource,
}

/// Marks the id of a data source result; the rest is the stream id.
const DATASOURCE_PREFIX: &str = "dsr_";

/// One downloadable piece of a run's data. Holds no bytes: `stream_id` names
/// the stream that has them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DataArtifact {
    #[serde(alias = "_id")]
    pub id: String,
    pub run_id: String,
    /// The `data` step, or the state key of a data source result.
    pub step_id: String,
    #[serde(default)]
    pub origin: ArtifactOrigin,
    pub name: String,
    #[serde(default)]
    pub format: ArtifactFormat,
    pub stream_id: String,
    #[serde(default)]
    pub shape: DataShape,
    #[serde(default)]
    pub items: u64,
    /// Size of the stored JSON lines, not of a converted download.
    #[serde(default)]
    pub bytes: u64,
    /// The data is a prefix of the whole answer.
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub source_id: String,
    #[serde(default)]
    pub operation: String,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "Utc::now")]
    pub expires_at: DateTime<Utc>,
}

impl Document for DataArtifact {
    const COLLECTION: &'static str = "data_artifacts";
    const KIND: &'static str = "data artifact";

    fn id(&self) -> &str {
        &self.id
    }
}

impl DataArtifact {
    pub fn curated(
        id: String,
        (run_id, step_id): (&str, &str),
        name: &str,
        format: ArtifactFormat,
        reference: &DataRef,
        keep: TimeDelta,
    ) -> Self {
        let created_at = Utc::now();
        Self {
            id,
            run_id: run_id.into(),
            step_id: step_id.into(),
            origin: ArtifactOrigin::DataNode,
            name: name.into(),
            format,
            created_at,
            expires_at: created_at + keep,
            ..Self::of_result(run_id, step_id, reference, keep)
        }
    }

    /// The entry of a data source result a run holds under `key`.
    pub fn of_result(run_id: &str, key: &str, reference: &DataRef, keep: TimeDelta) -> Self {
        let name = format!("{}.{}", reference.source_id, reference.operation);
        let name = name.trim_matches('.');
        Self {
            id: format!("{DATASOURCE_PREFIX}{}", reference.id),
            run_id: run_id.into(),
            step_id: key.into(),
            origin: ArtifactOrigin::Datasource,
            name: if name.is_empty() { key } else { name }.into(),
            format: ArtifactFormat::Jsonl,
            stream_id: reference.id.clone(),
            shape: reference.shape,
            items: reference.items,
            bytes: reference.bytes,
            truncated: reference.truncated,
            source_id: reference.source_id.clone(),
            operation: reference.operation.clone(),
            created_at: reference.created_at,
            expires_at: reference.created_at + keep,
        }
    }

    pub fn reference(&self) -> DataRef {
        DataRef {
            version: 1,
            id: self.stream_id.clone(),
            shape: self.shape,
            items: self.items,
            bytes: self.bytes,
            truncated: self.truncated,
            source_id: self.source_id.clone(),
            operation: self.operation.clone(),
            preview: Vec::new(),
            created_at: self.created_at,
        }
    }

    /// Safe in a `Content-Disposition` header.
    pub fn filename(&self) -> String {
        let safe = |c: char| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '_' };
        let stem: String = self.name.chars().map(safe).collect();
        let stem = stem.trim_matches(['.', '_']);
        format!("{}.{}", if stem.is_empty() { "data" } else { stem }, self.format.as_str())
    }

    /// The entry as the API and the MCP tools show it. `signed_url` replaces
    /// carrier's own download path (relative to the API root).
    pub fn manifest_entry(&self, signed_url: Option<String>) -> Value {
        let iso = |time: DateTime<Utc>| time.to_rfc3339_opts(SecondsFormat::Secs, true);
        json!({
            "id": self.id,
            "origin": self.origin,
            "step_id": self.step_id,
            "name": self.name,
            "format": self.format,
            "filename": self.filename(),
            "shape": self.shape,
            "items": self.items,
            "bytes": self.bytes,
            "truncated": self.truncated,
            "source_id": self.source_id,
            "operation": self.operation,
            "created_at": iso(self.created_at),
            "expires_at": iso(self.expires_at),
            "download_url": signed_url.unwrap_or_else(|| format!("/runs/{}/data/{}", self.run_id, self.id)),
        })
    }
}

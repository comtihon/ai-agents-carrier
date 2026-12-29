use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use carrier_core::model::{Document, Owned, Ownership, ResourceKind};
use carrier_core::Object;

use crate::risk::operation_writes;

use super::{CachePolicy, DataSourceAuth, OperationDefinition, PageLocation, Paginate, RetryPolicy, SheetBinding};

/// What a data source talks to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    #[default]
    Http,
    Graphql,
    /// Only read, never created: topics are event definitions now.
    Pubsub,
    Bigquery,
}

impl SourceKind {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Graphql => "graphql",
            Self::Pubsub => "pubsub",
            Self::Bigquery => "bigquery",
        }
    }
}

/// Settings of a stored `pubsub` source.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PubSubSpec {
    pub topic: String,
    pub subscription: String,
    pub project_id: String,
    pub event_schema: Option<Object>,
}

/// Settings of a `bigquery` source; what it can read is decided by IAM.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BigQuerySpec {
    /// Billing project; empty = the backend's own.
    pub project_id: String,
    /// Dataset location; empty = inferred.
    pub location: String,
    /// A query projected to scan more is refused before it runs; 0 = 20 GiB.
    pub maximum_bytes_billed: i64,
    /// More rows are an error, never a silent cut; 0 = 50 000.
    pub max_rows: i64,
}

/// Default of [`DataSourceDefinition::max_result_bytes`].
pub const DEFAULT_MAX_RESULT_BYTES: i64 = 512 * 1024 * 1024;

const fn max_result_bytes() -> i64 {
    DEFAULT_MAX_RESULT_BYTES
}

const fn timeout() -> f64 {
    30.0
}

/// A remote API and the operations callable on it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DataSourceDefinition {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub kind: SourceKind,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub auth: DataSourceAuth,
    #[serde(default)]
    pub default_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub operations: Vec<OperationDefinition>,
    /// Sheet bindings. Each is compiled into the operation of the same name:
    /// the editor reads the binding, everything else calls the operation.
    #[serde(default)]
    pub bindings: Vec<SheetBinding>,
    #[serde(default)]
    pub pubsub: Option<PubSubSpec>,
    #[serde(default)]
    pub bigquery: Option<BigQuerySpec>,
    #[serde(default)]
    pub cache: CachePolicy,
    #[serde(default = "timeout")]
    pub timeout_seconds: f64,
    #[serde(default)]
    pub retries: RetryPolicy,
    /// Encoded bytes after which a result is cut and marked truncated; 0 = no limit.
    #[serde(default = "max_result_bytes")]
    pub max_result_bytes: i64,
    /// The system it belongs to, where people say so; see [`Self::cluster`].
    #[serde(default, rename = "cluster", skip_serializing_if = "Option::is_none")]
    pub cluster_override: Option<String>,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(flatten)]
    pub ownership: Ownership,
}

impl Document for DataSourceDefinition {
    const COLLECTION: &'static str = "data_source_definitions";
    const KIND: &'static str = "Data source";

    fn id(&self) -> &str {
        &self.id
    }
}

impl Owned for DataSourceDefinition {
    const RESOURCE: ResourceKind = ResourceKind::DataSource;

    fn ownership(&self) -> &Ownership {
        &self.ownership
    }

    fn ownership_mut(&mut self) -> &mut Ownership {
        &mut self.ownership
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn stamp(&mut self, stored: Option<&Self>, now: DateTime<Utc>) {
        self.created_at = stored.and_then(|s| s.created_at).or(Some(now));
        self.updated_at = Some(now);
    }

    fn writing_operations(&self) -> BTreeSet<String> {
        self.operations.iter().filter(|op| operation_writes(self, op)).map(|op| op.name.clone()).collect()
    }
}

impl DataSourceDefinition {
    /// An empty source of `kind` at `base_url`.
    pub fn new(id: impl Into<String>, kind: SourceKind, base_url: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: String::new(),
            description: None,
            kind,
            base_url: base_url.into(),
            auth: DataSourceAuth::None,
            default_headers: BTreeMap::new(),
            operations: Vec::new(),
            bindings: Vec::new(),
            pubsub: None,
            bigquery: None,
            cache: CachePolicy::default(),
            timeout_seconds: timeout(),
            retries: RetryPolicy::default(),
            max_result_bytes: DEFAULT_MAX_RESULT_BYTES,
            cluster_override: None,
            created_at: None,
            updated_at: None,
            ownership: Ownership::default(),
        }
    }

    /// The system behind the source, to show sources of one system together.
    pub fn cluster(&self) -> String {
        if let Some(named) = &self.cluster_override {
            return named.clone();
        }
        let url = url::Url::parse(&self.base_url).ok();
        let host = url.as_ref().and_then(url::Url::host_str).unwrap_or_default();
        match (self.kind, host) {
            (SourceKind::Bigquery, _) => "BigQuery".into(),
            (_, "sheets.googleapis.com") => "Google Sheets".into(),
            (_, "") => "Other".into(),
            (_, host) => ["api.", "www."].iter().find_map(|p| host.strip_prefix(p)).unwrap_or(host).to_owned(),
        }
    }

    pub fn operation(&self, name: &str) -> Option<&OperationDefinition> {
        self.operations.iter().find(|op| op.name == name)
    }

    pub fn binding(&self, name: &str) -> Option<&SheetBinding> {
        self.bindings.iter().find(|b| b.name == name)
    }

    /// `name`, or the id of an unnamed source.
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        }
    }

    /// Byte ceiling of one result; `None` when switched off.
    pub fn byte_limit(&self) -> Option<u64> {
        u64::try_from(self.max_result_bytes).ok().filter(|b| *b > 0)
    }

    /// Where the pagination arguments of `op` go.
    pub fn page_location(&self, op: &OperationDefinition, paginate: &Paginate) -> PageLocation {
        match paginate.location {
            PageLocation::Auto if self.kind == SourceKind::Graphql => PageLocation::Variables,
            PageLocation::Auto if op.reads_by_verb() => PageLocation::Query,
            PageLocation::Auto => PageLocation::Body,
            stated => stated,
        }
    }
}

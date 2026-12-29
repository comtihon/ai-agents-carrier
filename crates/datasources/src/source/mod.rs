//! The kinds of APIs a data source can be, behind one trait.

mod bigquery;
mod graphql;
mod http;
mod paged;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;

use carrier_core::ports::RecordStream;
use carrier_core::{Result, Value};
use carrier_net::HttpClient;

use crate::credentials::Credentials;
use crate::model::{DataSourceDefinition, OperationDefinition, SourceKind};
use crate::template::Scope;
use crate::traffic::Traffic;

pub(crate) use http::user_agent;

/// One invocation of one operation, with everything its templates refer to.
pub(crate) struct Call {
    pub source: Arc<DataSourceDefinition>,
    pub op: OperationDefinition,
    pub scope: Scope,
    /// Records the caller wants; `None` = all of them.
    pub limit: Option<u64>,
    pub traffic: Arc<Traffic>,
}

/// Set when a fetch stopped before the source had no more: the result is a
/// prefix.
#[derive(Debug, Clone, Default)]
pub(crate) struct Cut(Arc<AtomicBool>);

impl Cut {
    pub fn mark(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_marked(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// What an operation answers.
pub(crate) enum Fetched {
    /// One response that is not a list.
    Document(Value),
    /// Records, fetched as they are read. `cut` is final once they are.
    Records { records: RecordStream, cut: Cut },
}

/// Runs operations of one kind of source.
#[async_trait]
pub(crate) trait SourceAdapter: Send + Sync {
    async fn fetch(&self, call: Arc<Call>) -> Result<Fetched>;
    /// The request the call would make, for an approver.
    fn target(&self, call: &Call) -> Result<String>;
}

/// Adapters of all kinds.
pub(crate) struct Adapters {
    http: paged::Paged<http::Http>,
    graphql: paged::Paged<graphql::GraphQl>,
    bigquery: bigquery::BigQuery,
}

impl Adapters {
    pub fn new(client: HttpClient, credentials: Arc<Credentials>) -> Self {
        Self {
            http: paged::Paged::new(client.clone(), Arc::clone(&credentials), http::Http),
            graphql: paged::Paged::new(client.clone(), Arc::clone(&credentials), graphql::GraphQl),
            bigquery: bigquery::BigQuery::new(client, credentials),
        }
    }

    /// Talk to another BigQuery endpoint (an emulator).
    pub fn set_bigquery_endpoint(&mut self, endpoint: &str) {
        self.bigquery.set_endpoint(endpoint);
    }

    pub fn of(&self, source: &DataSourceDefinition) -> &dyn SourceAdapter {
        match source.kind {
            SourceKind::Graphql => &self.graphql,
            SourceKind::Bigquery => &self.bigquery,
            // A stored `pubsub` source has no operations, so none reaches this.
            SourceKind::Http | SourceKind::Pubsub => &self.http,
        }
    }
}

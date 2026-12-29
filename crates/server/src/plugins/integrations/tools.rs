use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_config::settings::DATASOURCES_MCP;
use carrier_core::ports::{McpTools, ToolSpec};
use carrier_core::{Object, Result, Value};
use carrier_integrations::mcp::McpRegistry;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// How long the list of data source tools is good for: they change with every
/// data source, in any replica.
const FRESH: Duration = Duration::from_secs(10);

/// The tools of all MCP servers. Carrier's own server of data sources cannot be
/// loaded with the others, as it starts with this very process.
pub(super) struct Tools {
    registry: Arc<McpRegistry>,
    read: Mutex<Option<Instant>>,
}

impl Tools {
    pub(super) fn new(registry: Arc<McpRegistry>) -> Self {
        Self { registry, read: Mutex::new(None) }
    }

    async fn read_datasources(&self) {
        let mut read = self.read.lock().await;
        if read.is_some_and(|at| at.elapsed() < FRESH) {
            return;
        }
        if let Err(error) = self.registry.refresh(DATASOURCES_MCP).await {
            tracing::warn!(%error, "the data source tools could not be read; the last known ones stay");
        }
        *read = Some(Instant::now());
    }
}

#[async_trait]
impl McpTools for Tools {
    async fn list(&self) -> Result<Vec<ToolSpec>> {
        self.read_datasources().await;
        self.registry.list().await
    }

    async fn call(&self, tool: &str, arguments: Object) -> Result<Value> {
        if self.registry.server_of(tool).is_none() {
            self.read_datasources().await;
        }
        self.registry.call(tool, arguments).await
    }
}

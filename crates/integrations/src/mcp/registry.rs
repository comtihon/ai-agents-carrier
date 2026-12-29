//! The tools of the configured servers, for carrier's own steps.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{McpTools, ToolSpec};
use carrier_core::{json, Error, Object, Result, Value};
use tokio::sync::Mutex;
use tokio::time::Instant;

use super::servers::{McpServers, Narrowing, Upstream};
use crate::shared::json::text;

/// How often servers that could not be reached are tried again.
const RETRY_AFTER: Duration = Duration::from_secs(30);

type Loaded = HashMap<String, Arc<Vec<ToolSpec>>>;

/// Implements [`McpTools`] over all servers. Of two tools with one name the
/// first server's is used.
pub struct McpRegistry {
    servers: McpServers,
    loaded: RwLock<Loaded>,
    last_try: Mutex<Option<Instant>>,
}

fn specs(tools: &[Value]) -> Vec<ToolSpec> {
    let spec = |tool: &Value| ToolSpec {
        name: text(&tool["name"]),
        description: text(&tool["description"]),
        input_schema: if tool["inputSchema"].is_object() {
            tool["inputSchema"].clone()
        } else {
            json!({"type": "object"})
        },
    };
    tools.iter().map(spec).filter(|t| !t.name.is_empty()).collect()
}

impl McpRegistry {
    /// No server is contacted until tools are asked for or [`Self::refresh`]
    /// is called.
    pub fn new(servers: McpServers) -> Self {
        Self { servers, loaded: RwLock::default(), last_try: Mutex::new(None) }
    }

    fn loaded(&self) -> Loaded {
        self.loaded.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Read the tools of one server again and replace the old ones at once.
    /// For servers that are not loaded at startup, and after a change.
    pub async fn refresh(&self, name: &str) -> Result<()> {
        let Some(upstream) = self.servers.get(name) else {
            tracing::debug!(server = name, "no such MCP server, nothing to refresh");
            return Ok(());
        };
        let tools = specs(&upstream.list_tools(&Narrowing::default()).await?);
        let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
        tracing::info!(server = name, ?names, "MCP tools loaded");
        let mut loaded = self.loaded.write().unwrap_or_else(PoisonError::into_inner);
        loaded.insert(name.to_owned(), Arc::new(tools));
        Ok(())
    }

    /// Load every eager server that is not loaded yet. One that cannot be
    /// reached is tried again later and does not keep the others away.
    pub async fn load(&self) {
        let loaded = self.loaded();
        let missing: Vec<_> =
            self.servers.usable().filter(|u| u.server.eager_start && !loaded.contains_key(&u.server.name)).collect();
        if missing.is_empty() {
            return;
        }
        let mut last_try = self.last_try.lock().await;
        if last_try.is_some_and(|at| at.elapsed() < RETRY_AFTER) {
            return;
        }
        let refresh = |upstream: &Arc<Upstream>| {
            let name = upstream.server.name.clone();
            async move {
                if let Err(error) = self.refresh(&name).await {
                    tracing::warn!(server = name, %error, "loading MCP tools failed");
                }
            }
        };
        futures::future::join_all(missing.into_iter().map(refresh)).await;
        *last_try = Some(Instant::now());
    }

    /// The server that provides `tool`.
    fn provider(&self, tool: &str) -> Option<&Arc<Upstream>> {
        let loaded = self.loaded();
        let provides =
            |u: &&Arc<Upstream>| loaded.get(&u.server.name).is_some_and(|tools| tools.iter().any(|t| t.name == tool));
        self.servers.usable().find(provides)
    }

    /// Name of the server that provides `tool`.
    pub fn server_of(&self, tool: &str) -> Option<String> {
        self.provider(tool).map(|u| u.server.name.clone())
    }
}

#[async_trait]
impl McpTools for McpRegistry {
    async fn list(&self) -> Result<Vec<ToolSpec>> {
        self.load().await;
        let loaded = self.loaded();
        let mut tools: Vec<ToolSpec> = Vec::new();
        for tool in self.servers.usable().filter_map(|u| loaded.get(&u.server.name)).flat_map(|t| t.iter()) {
            if !tools.iter().any(|t| t.name == tool.name) {
                tools.push(tool.clone());
            }
        }
        Ok(tools)
    }

    async fn call(&self, tool: &str, arguments: Object) -> Result<Value> {
        if self.provider(tool).is_none() {
            self.load().await;
        }
        let upstream = self
            .provider(tool)
            .ok_or_else(|| Error::NotFound(format!("MCP tool '{tool}' is not offered by any configured server")))?;
        upstream.call_tool(tool, &arguments, &Narrowing::default()).await
    }

    fn server_of(&self, tool: &str) -> Option<String> {
        Self::server_of(self, tool)
    }
}

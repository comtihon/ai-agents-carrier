//! JSON-RPC messages of the Model Context Protocol, for any transport.

use async_trait::async_trait;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::mask::mask_text;

use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

/// The revision carrier speaks.
pub(super) const VERSION: &str = "2025-06-18";
/// A server that never stops paging must not hold a step.
const MAX_PAGES: usize = 100;

/// An initialized connection to one MCP server.
#[async_trait]
pub trait Rpc: Send {
    /// Call `method` and wait for its result.
    async fn request(&mut self, method: &str, params: Value) -> ApiResult<Value>;
}

pub(super) fn request(id: u64, method: &str, params: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

pub(super) fn notification(method: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": method})
}

pub(super) fn initialize_params() -> Value {
    json!({
        "protocolVersion": VERSION,
        "capabilities": {},
        "clientInfo": {"name": "carrier", "version": env!("CARGO_PKG_VERSION")},
    })
}

/// The result in `message` if it answers request `id`.
pub(super) fn answer(message: &Value, id: u64) -> Option<Result<Value>> {
    if message["id"] != id || message.get("method").is_some() {
        return None;
    }
    Some(match message.get("error") {
        Some(error) => {
            let why = mask_text(&text(&error["message"]));
            Err(Error::Upstream(format!("MCP error {}: {why}", text(&error["code"]))))
        }
        None => Ok(message["result"].clone()),
    })
}

/// The server's tools as it describes them.
pub async fn list_tools(rpc: &mut dyn Rpc) -> ApiResult<Vec<Value>> {
    let mut tools = Vec::new();
    let mut params = json!({});
    for _ in 0..MAX_PAGES {
        let page = rpc.request("tools/list", params).await?;
        tools.extend_from_slice(items(&page["tools"]));
        match page["nextCursor"].as_str().filter(|c| !c.is_empty()) {
            Some(cursor) => params = json!({"cursor": cursor}),
            None => break,
        }
    }
    Ok(tools)
}

/// Call a tool; its raw result, which may say `isError`.
pub async fn call_tool(rpc: &mut dyn Rpc, name: &str, arguments: &Object) -> ApiResult<Value> {
    rpc.request("tools/call", json!({"name": name, "arguments": arguments})).await
}

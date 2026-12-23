//! The server side of MCP, without state between requests.

use async_trait::async_trait;
use carrier_core::{json, Error, Object, Result, Value};

use super::protocol::VERSION;
use crate::shared::json::text;

/// Tools offered to MCP clients.
#[async_trait]
pub trait McpService: Send + Sync {
    /// Name of the server.
    fn name(&self) -> &str;
    /// The tools this client may see, as MCP describes them.
    async fn list_tools(&self) -> Result<Vec<Value>>;
    /// Call one. An `Err` is reported to the model as a failed call.
    async fn call_tool(&self, name: &str, arguments: Object) -> Result<Value>;
}

/// The result of a tool call that failed.
pub(super) fn failed_call(why: &str) -> Value {
    json!({"content": [{"type": "text", "text": why}], "isError": true})
}

/// Answer one JSON-RPC message of a client. `None`: a notification, answered
/// with an empty `202`.
pub async fn respond(service: &dyn McpService, message: &Value) -> Option<Value> {
    let id = message.get("id").filter(|id| !id.is_null())?;
    let reply = |field: &str, value: Value| {
        let mut reply = json!({"jsonrpc": "2.0", "id": id});
        reply[field] = value;
        Some(reply)
    };
    let refuse = |code: i64, why: &str| reply("error", json!({"code": code, "message": why}));
    let params = &message["params"];
    match message["method"].as_str() {
        Some("initialize") => reply(
            "result",
            json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or(VERSION),
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": service.name(), "version": env!("CARGO_PKG_VERSION")},
            }),
        ),
        Some("ping") => reply("result", json!({})),
        Some("tools/list") => match service.list_tools().await {
            Ok(tools) => reply("result", json!({"tools": tools})),
            Err(error) => refuse(-32603, &error.to_string()),
        },
        Some("tools/call") => {
            let arguments = match &params["arguments"] {
                Value::Null => Object::new(),
                Value::Object(arguments) => arguments.clone(),
                _ => return refuse(-32602, "arguments must be an object"),
            };
            let called = service.call_tool(&text(&params["name"]), arguments).await;
            reply("result", called.unwrap_or_else(|error: Error| failed_call(&error.to_string())))
        }
        Some(method) => refuse(-32601, &format!("Method not found: {method}")),
        None => refuse(-32600, "Invalid request"),
    }
}

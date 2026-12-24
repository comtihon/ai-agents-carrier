//! The server side of MCP over streamable HTTP, without sessions: every POST
//! is one JSON-RPC message, answered with JSON, or with a stream of one event
//! for a client that accepts nothing else. Enough for a server that only has
//! tools and never sends anything on its own.

use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use carrier_core::ports::ToolSpec;
use carrier_core::{json, Object, Result, Value};
use serde::Deserialize;

use super::layers::text;
use super::parse::body;

/// Newest first. A client asking for another version is offered the newest.
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const VERSION_HEADER: &str = "mcp-protocol-version";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;

/// Tools as the caller of this request may use them.
#[async_trait]
pub trait ToolService: Send + Sync {
    async fn list(&self) -> Result<Vec<ToolSpec>>;

    /// The content blocks of the answer. An error is shown to the model as a
    /// failed call, with its text.
    async fn call(&self, tool: &str, arguments: Object) -> Result<Vec<Value>>;

    /// For a tool whose answer is one text: the schema of `{"result": text}`,
    /// which is then sent beside the text.
    fn output_schema(&self, tool: &str) -> Option<Value> {
        let _ = tool;
        None
    }
}

pub struct McpServer {
    pub name: &'static str,
    pub instructions: &'static str,
    /// `Host` values served besides loopback; `host:*` stands for any port.
    /// Keeps web pages from reaching the endpoint through a rebound name.
    pub hosts: Vec<String>,
}

const LOOPBACK: [&str; 6] = ["127.0.0.1", "127.0.0.1:*", "localhost", "localhost:*", "[::1]", "[::1]:*"];

fn matches(pattern: &str, value: &str) -> bool {
    match pattern.strip_suffix(":*") {
        Some(host) => value.strip_prefix(host).is_some_and(|rest| rest.starts_with(':')),
        None => pattern == value,
    }
}

#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Object,
}

struct Fault(i64, String);

impl Fault {
    fn message(&self, id: &Value) -> Value {
        let Self(code, message) = self;
        json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
    }
}

/// How the client wants the answer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Json,
    Event,
}

impl Shape {
    /// Clients have to accept both, and most say so; JSON it is then. `None`:
    /// neither.
    fn accepted(headers: &HeaderMap) -> Option<Self> {
        let values: Vec<_> = headers.get_all(header::ACCEPT).iter().filter_map(|value| value.to_str().ok()).collect();
        if values.is_empty() {
            return Some(Self::Json);
        }
        let kinds: Vec<String> = values
            .iter()
            .flat_map(|value| value.split(','))
            .map(|kind| kind.split(';').next().unwrap_or_default().trim().to_ascii_lowercase())
            .collect();
        let accepts = |wanted: &[&str]| kinds.iter().any(|kind| wanted.contains(&kind.as_str()));
        if accepts(&["application/json", "application/*", "*/*"]) {
            return Some(Self::Json);
        }
        accepts(&["text/event-stream", "text/*"]).then_some(Self::Event)
    }

    fn reply(self, reply: &Value) -> Response {
        match self {
            Self::Json => axum::Json(reply).into_response(),
            Self::Event => {
                let headers = [(header::CONTENT_TYPE, "text/event-stream"), (header::CACHE_CONTROL, "no-cache")];
                (headers, format!("event: message\ndata: {reply}\n\n")).into_response()
            }
        }
    }
}

fn failure(status: StatusCode, id: Value, fault: Fault) -> Response {
    (status, axum::Json(fault.message(&id))).into_response()
}

impl McpServer {
    /// Answer an authenticated request.
    pub async fn answer(&self, tools: Arc<dyn ToolService>, request: Request) -> Response {
        if let Some(refusal) = self.refuse_origin(request.headers()) {
            return refusal;
        }
        if request.method() != Method::POST {
            // No stream to listen on and no session to end.
            return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response();
        }
        let Some(shape) = Shape::accepted(request.headers()) else {
            let fault = Fault(INVALID_REQUEST, "Not Acceptable: accept application/json or text/event-stream".into());
            return failure(StatusCode::NOT_ACCEPTABLE, Value::Null, fault);
        };
        // Not sent with `initialize`, which negotiates it.
        let version = text(request.headers(), VERSION_HEADER).filter(|version| !VERSIONS.contains(version));
        if let Some(version) = version {
            let why =
                format!("Bad Request: Unsupported protocol version: {version}. Supported: {}", VERSIONS.join(", "));
            return failure(StatusCode::BAD_REQUEST, Value::Null, Fault(INVALID_REQUEST, why));
        }
        let json_body = text(request.headers(), header::CONTENT_TYPE.as_str())
            .is_some_and(|kind| kind.trim_start().to_ascii_lowercase().starts_with("application/json"));
        if !json_body {
            return (StatusCode::BAD_REQUEST, "Invalid Content-Type header").into_response();
        }
        let content = match body(request, &()).await {
            Ok(content) => content,
            Err(refusal) => return refusal.into_response(),
        };
        let message: Value = match serde_json::from_slice(&content) {
            Ok(message) => message,
            Err(error) => {
                return failure(
                    StatusCode::BAD_REQUEST,
                    Value::Null,
                    Fault(PARSE_ERROR, format!("Parse error: {error}")),
                )
            }
        };
        let valid = message.is_object() && message["jsonrpc"] == "2.0";
        let Some(message) = valid.then(|| Message::deserialize(message).ok()).flatten() else {
            let fault = Fault(INVALID_REQUEST, "Expected one JSON-RPC 2.0 message".into());
            return failure(StatusCode::BAD_REQUEST, Value::Null, fault);
        };
        // Notifications, and answers to requests this server never sends.
        let (Some(id), Some(method)) = (message.id, message.method) else {
            return StatusCode::ACCEPTED.into_response();
        };
        match self.reply(&*tools, &method, message.params).await {
            Ok(result) => shape.reply(&json!({ "jsonrpc": "2.0", "id": id, "result": result })),
            Err(fault) => shape.reply(&fault.message(&id)),
        }
    }

    fn refuse_origin(&self, headers: &HeaderMap) -> Option<Response> {
        let known = |value: &str| {
            LOOPBACK.into_iter().chain(self.hosts.iter().map(String::as_str)).any(|pattern| matches(pattern, value))
        };
        if !text(headers, header::HOST.as_str()).is_some_and(known) {
            return Some((StatusCode::MISDIRECTED_REQUEST, "Invalid Host header").into_response());
        }
        let origin = text(headers, header::ORIGIN.as_str()).filter(|origin| !origin.is_empty())?;
        let host = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://"));
        (!host.is_some_and(known)).then(|| (StatusCode::FORBIDDEN, "Invalid Origin header").into_response())
    }

    async fn reply(&self, tools: &dyn ToolService, method: &str, params: Object) -> Result<Value, Fault> {
        match method {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Value::as_str);
                let version = asked.filter(|version| VERSIONS.contains(version)).unwrap_or(VERSIONS[0]);
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": self.name, "version": env!("CARGO_PKG_VERSION") },
                    "instructions": self.instructions,
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => {
                let listed = tools.list().await.map_err(|error| {
                    tracing::error!(server = self.name, %error, "tools could not be listed");
                    Fault(INTERNAL_ERROR, "Internal error".into())
                })?;
                let entry = |tool: ToolSpec| {
                    let output = tools.output_schema(&tool.name);
                    let mut entry =
                        json!({ "name": tool.name, "description": tool.description, "inputSchema": tool.input_schema });
                    if let Some(schema) = output {
                        entry["outputSchema"] = schema;
                    }
                    entry
                };
                Ok(json!({ "tools": listed.into_iter().map(entry).collect::<Vec<_>>() }))
            }
            "tools/call" => {
                let Some(tool) = params.get("name").and_then(Value::as_str) else {
                    return Err(Fault(INVALID_PARAMS, "tools/call needs the name of a tool".into()));
                };
                let arguments = match params.get("arguments") {
                    None | Some(Value::Null) => Object::new(),
                    Some(Value::Object(arguments)) => arguments.clone(),
                    Some(_) => return Err(Fault(INVALID_PARAMS, "arguments must be an object".into())),
                };
                Ok(match tools.call(tool, arguments).await {
                    Ok(content) => {
                        let text = tools.output_schema(tool).and_then(|_| content.first()?.get("text").cloned());
                        let mut result = json!({ "content": content, "isError": false });
                        if let Some(text) = text {
                            result["structuredContent"] = json!({ "result": text });
                        }
                        result
                    }
                    Err(error) => {
                        json!({ "content": [{ "type": "text", "text": error.to_string() }], "isError": true })
                    }
                })
            }
            other => Err(Fault(METHOD_NOT_FOUND, format!("Method not found: {other}"))),
        }
    }
}

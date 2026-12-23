//! Anthropic's Messages API.

use carrier_core::ports::{ChatMessage, ChatResponse, ChatRole, ToolCall, Usage};
use carrier_core::{json, Error, Result, Value};

use super::transport::Call;
use crate::shared::json::{first_text, items, text};

const VERSION: &str = "2026-10-21";
/// What gateways that copy the API understand.
const COMPATIBLE_VERSION: &str = "2023-06-01";

pub(super) async fn chat(call: Call<'_>) -> Result<ChatResponse> {
    let base = call.endpoint.base_url.trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    let first_party = carrier_net::binding::url_host(base) == "api.anthropic.com";
    let version = if first_party { VERSION } else { COMPATIBLE_VERSION };
    let answer = call
        .post(&format!("{base}/v1/messages"), &body(&call), |request| {
            request.header("x-api-key", call.credential).header("anthropic-version", version)
        })
        .await?;
    read(&call, &answer)
}

fn body(call: &Call<'_>) -> Value {
    let mut body = json!({
        "model": call.model,
        "max_tokens": call.max_tokens,
        "messages": messages(call.turns()),
    });
    let system = call.system();
    if !system.is_empty() {
        body["system"] = json!(system);
    }
    if !call.request.tools.is_empty() {
        let tool = |t: &carrier_core::ports::ToolSpec| json!({"name": t.name, "description": t.description, "input_schema": t.input_schema});
        body["tools"] = call.request.tools.iter().map(tool).collect();
    }
    if let Some(schema) = &call.request.response_schema {
        let mut schema = schema.clone();
        close_objects(&mut schema);
        body["output_config"] = json!({"format": {"type": "json_schema", "schema": schema}});
    }
    body
}

/// The API accepts only object schemas that say `additionalProperties: false`.
fn close_objects(schema: &mut Value) {
    match schema {
        Value::Object(map) => {
            if map.get("type").is_some_and(|t| t == "object") && !map.contains_key("additionalProperties") {
                map.insert("additionalProperties".into(), json!(false));
            }
            map.values_mut().for_each(close_objects);
        }
        Value::Array(list) => list.iter_mut().for_each(close_objects),
        _ => {}
    }
}

/// Turns alternate: the results of parallel tool calls share one user message.
fn messages<'a>(turns: impl Iterator<Item = &'a ChatMessage>) -> Value {
    let mut messages: Vec<(&str, Vec<Value>)> = Vec::new();
    for turn in turns {
        let (role, blocks) = match turn.role {
            ChatRole::Assistant => {
                let calls = turn.tool_calls.iter();
                let calls =
                    calls.map(|c| json!({"type": "tool_use", "id": c.id, "name": c.name, "input": c.arguments}));
                ("assistant", text_block(&turn.content).into_iter().chain(calls).collect())
            }
            ChatRole::Tool => {
                let id = turn.tool_call_id.as_deref().unwrap_or_default();
                ("user", vec![json!({"type": "tool_result", "tool_use_id": id, "content": turn.content})])
            }
            _ => ("user", text_block(&turn.content).into_iter().collect::<Vec<_>>()),
        };
        match messages.last_mut() {
            _ if blocks.is_empty() => {}
            Some((last, content)) if *last == role => content.extend(blocks),
            _ => messages.push((role, blocks)),
        }
    }
    messages.into_iter().map(|(role, content)| json!({"role": role, "content": content})).collect()
}

/// Empty text blocks are refused.
fn text_block(content: &str) -> Option<Value> {
    (!content.trim().is_empty()).then(|| json!({"type": "text", "text": content}))
}

fn read(call: &Call<'_>, answer: &Value) -> Result<ChatResponse> {
    let blocks = items(&answer["content"]);
    let of_type = |kind: &'static str| blocks.iter().filter(move |b| b["type"] == kind);
    let calls: Vec<_> = of_type("tool_use")
        .map(|b| ToolCall { id: text(&b["id"]), name: text(&b["name"]), arguments: b["input"].clone() })
        .collect();
    match answer["stop_reason"].as_str().unwrap_or_default() {
        "refusal" => {
            let details = &answer["stop_details"];
            let why = first_text([&details["explanation"], &details["category"], &json!("no reason given")]);
            return Err(call.error(Error::Upstream, &format!("the model declined the request: {why}")));
        }
        // Nothing in such an answer may be used; asking again can succeed.
        "schema_enforcement_failed" => {
            return Err(call.error(Error::Unavailable, "the answer did not match the schema"));
        }
        "max_tokens" if !calls.is_empty() => return Err(call.cut_tool_call()),
        _ => {}
    }
    let content: String = of_type("text").map(|b| text(&b["text"])).collect();
    let tokens = |field: &str| answer["usage"][field].as_u64().unwrap_or_default();
    let usage = Usage {
        input_tokens: tokens("input_tokens"),
        output_tokens: tokens("output_tokens"),
        cache_read_tokens: tokens("cache_read_input_tokens"),
        cache_write_tokens: tokens("cache_creation_input_tokens"),
        cost_usd: 0.0,
    };
    Ok(call.response(content, calls, usage, &answer["model"]))
}

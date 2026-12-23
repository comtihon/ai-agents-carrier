//! Chat completions of OpenAI and everything that copies them.

use carrier_core::ports::{ChatMessage, ChatResponse, ChatRole, ToolCall, Usage};
use carrier_core::{json, Error, Result, Value};

use super::transport::Call;
use crate::shared::json::{items, text};

pub(super) async fn chat(call: Call<'_>) -> Result<ChatResponse> {
    let url = format!("{}/chat/completions", call.endpoint.base_url.trim_end_matches('/'));
    let answer = call.post(&url, &body(&call), |request| request.bearer_auth(call.credential)).await?;
    read(&call, &answer)
}

fn body(call: &Call<'_>) -> Value {
    let messages: Value = call.request.messages.iter().map(message).collect();
    let mut body = json!({"model": call.model, "messages": messages});
    // OpenAI's reasoning models refuse the old name, most copies do not know
    // the new one.
    let first_party = carrier_net::binding::url_host(&call.endpoint.base_url) == "api.openai.com";
    body[if first_party { "max_completion_tokens" } else { "max_tokens" }] = json!(call.max_tokens);
    if !call.request.tools.is_empty() {
        let tool = |t: &carrier_core::ports::ToolSpec| {
            let function = json!({"name": t.name, "description": t.description, "parameters": t.input_schema});
            json!({"type": "function", "function": function})
        };
        body["tools"] = call.request.tools.iter().map(tool).collect();
    }
    if let Some(schema) = &call.request.response_schema {
        // Not `strict`: that accepts only schemas with every property required.
        body["response_format"] = json!({"type": "json_schema", "json_schema": {"name": "response", "schema": schema}});
    }
    body
}

fn message(message: &ChatMessage) -> Value {
    let role = match message.role {
        ChatRole::System => "system",
        ChatRole::User => "user",
        ChatRole::Assistant => "assistant",
        ChatRole::Tool => "tool",
    };
    let mut wire = json!({"role": role, "content": message.content});
    if !message.tool_calls.is_empty() {
        let call = |c: &ToolCall| {
            let function = json!({"name": c.name, "arguments": c.arguments.to_string()});
            json!({"id": c.id, "type": "function", "function": function})
        };
        wire["tool_calls"] = message.tool_calls.iter().map(call).collect();
    }
    if let Some(id) = &message.tool_call_id {
        wire["tool_call_id"] = json!(id);
    }
    wire
}

fn read(call: &Call<'_>, answer: &Value) -> Result<ChatResponse> {
    let choice = &answer["choices"][0];
    let message = &choice["message"];
    if !message.is_object() {
        // Routers report an upstream failure in a 200 answer.
        let why = text(&answer["error"]["message"]);
        let why = if why.is_empty() { "the answer has no choices" } else { &why };
        return Err(call.error(Error::Upstream, why));
    }
    if let Some(why) = message["refusal"].as_str().filter(|r| !r.is_empty()) {
        return Err(call.error(Error::Upstream, &format!("the model declined the request: {why}")));
    }
    let cut = choice["finish_reason"] == "length";
    if choice["finish_reason"] == "content_filter" {
        return Err(call.error(Error::Upstream, "the answer was withheld by the provider's content filter"));
    }
    let mut calls = Vec::new();
    for wire in items(&message["tool_calls"]) {
        let function = &wire["function"];
        let name = text(&function["name"]);
        let raw = text(&function["arguments"]);
        let arguments = match &function["arguments"] {
            // Some copies send the object itself.
            object @ Value::Object(_) => object.clone(),
            _ if raw.trim().is_empty() => json!({}),
            _ => serde_json::from_str(&raw).map_err(|_| match cut {
                true => call.cut_tool_call(),
                false => call.error(Error::Upstream, &format!("the arguments of tool call '{name}' are not JSON")),
            })?,
        };
        calls.push(ToolCall { id: text(&wire["id"]), name, arguments });
    }
    let content = match &message["content"] {
        Value::Array(parts) => parts.iter().map(|p| text(&p["text"])).collect(),
        other => text(other),
    };
    let count = |value: &Value| value.as_u64().unwrap_or_default();
    let usage = &answer["usage"];
    let cached = count(&usage["prompt_tokens_details"]["cached_tokens"]);
    let usage = Usage {
        input_tokens: count(&usage["prompt_tokens"]).saturating_sub(cached),
        output_tokens: count(&usage["completion_tokens"]),
        cache_read_tokens: cached,
        cache_write_tokens: 0,
        // OpenRouter reports what a request cost.
        cost_usd: usage["cost"].as_f64().unwrap_or_default(),
    };
    Ok(call.response(content, calls, usage, &answer["model"]))
}

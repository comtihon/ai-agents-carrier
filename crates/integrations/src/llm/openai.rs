//! Chat completions of OpenAI and everything that copies them.

use carrier_core::ports::{ChatMessage, ChatResponse, ChatRole, ChatStream, ToolCall, Usage};
use carrier_core::{json, Error, Result, Value};

use super::streaming::{self, Assemble};
use super::transport::{Call, Wire};
use crate::shared::json::{items, text};

pub(super) async fn chat(call: &Call) -> Result<ChatResponse> {
    read(call, &call.post(&wire(call, false)).await?)
}

pub(super) async fn stream(call: Call) -> Result<ChatStream> {
    let response = call.open(&wire(&call, true)).await?;
    Ok(streaming::answer(call, response, Pieces::default(), read))
}

fn wire(call: &Call, streamed: bool) -> Wire {
    let mut body = body(call);
    if streamed {
        body["stream"] = json!(true);
        // Without it nothing says what the answer cost.
        body["stream_options"] = json!({"include_usage": true});
    }
    Wire {
        url: format!("{}/chat/completions", call.endpoint.base_url.trim_end_matches('/')),
        headers: vec![("authorization", format!("Bearer {}", call.credential))],
        body,
    }
}

/// The chunks of a streamed answer, put together again.
#[derive(Default)]
struct Pieces {
    model: Value,
    usage: Value,
    finish_reason: Value,
    content: String,
    refusal: String,
    calls: Vec<PartialCall>,
    begun: bool,
}

#[derive(Default)]
struct PartialCall {
    index: Value,
    id: String,
    name: String,
    /// JSON text in pieces, or the object itself.
    arguments: Value,
}

impl Pieces {
    /// Add to the call a piece belongs to. Some copies leave out the index, or
    /// give every call the same one; there a new id is a new call.
    fn add_call(&mut self, piece: &Value) {
        let (index, id) = (&piece["index"], text(&piece["id"]));
        let same = |call: &&mut PartialCall| {
            let other = !id.is_empty() && !call.id.is_empty() && call.id != id;
            !other && (index.is_null() || call.index == *index)
        };
        let known = self.calls.iter_mut().rev().find(same);
        let mut new = PartialCall { index: index.clone(), ..PartialCall::default() };
        let begun = known.is_some();
        let call = known.unwrap_or(&mut new);
        for (kept, given) in [(&mut call.id, id.clone()), (&mut call.name, text(&piece["function"]["name"]))] {
            if kept.is_empty() {
                *kept = given;
            }
        }
        match &piece["function"]["arguments"] {
            Value::String(more) => call.arguments = json!(text(&call.arguments) + more),
            Value::Null => {}
            whole => call.arguments = whole.clone(),
        }
        if !begun {
            self.calls.push(new);
        }
    }
}

impl Assemble for Pieces {
    fn take(&mut self, mut chunk: Value) -> String {
        for (field, kept) in [("model", &mut self.model), ("usage", &mut self.usage)] {
            if !chunk[field].is_null() {
                *kept = chunk[field].take();
            }
        }
        let choice = &chunk["choices"][0];
        if !choice.is_object() {
            return String::new();
        }
        self.begun = true;
        if !choice["finish_reason"].is_null() {
            self.finish_reason = choice["finish_reason"].clone();
        }
        let delta = &choice["delta"];
        self.refusal.push_str(delta["refusal"].as_str().unwrap_or_default());
        for piece in items(&delta["tool_calls"]) {
            self.add_call(piece);
        }
        let more = content(&delta["content"]);
        self.content.push_str(&more);
        more
    }

    /// The usage comes after the last choice, so only the end of the stream
    /// is the end.
    fn ended(&self) -> bool {
        false
    }

    fn whole(&self) -> bool {
        !self.finish_reason.is_null()
    }

    fn finish(self) -> Value {
        let call =
            |call: PartialCall| json!({"id": call.id, "function": {"name": call.name, "arguments": call.arguments}});
        let calls: Value = self.calls.into_iter().map(call).collect();
        let message = json!({"content": self.content, "refusal": self.refusal, "tool_calls": calls});
        let choice = json!({"finish_reason": self.finish_reason, "message": message});
        let choices = if self.begun { json!([choice]) } else { json!([]) };
        json!({"model": self.model, "usage": self.usage, "choices": choices})
    }
}

/// Text, which some copies send in parts.
fn content(content: &Value) -> String {
    match content {
        Value::Array(parts) => parts.iter().map(|p| text(&p["text"])).collect(),
        other => text(other),
    }
}

fn body(call: &Call) -> Value {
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

fn read(call: &Call, answer: &Value) -> Result<ChatResponse> {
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
    let content = content(&message["content"]);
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

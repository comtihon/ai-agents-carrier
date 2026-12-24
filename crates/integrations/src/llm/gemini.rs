//! Gemini's `generateContent`, on the Gemini API or Vertex AI.

use std::collections::HashMap;

use carrier_core::ports::{ChatMessage, ChatResponse, ChatRole, ChatStream, ToolCall, Usage};
use carrier_core::{json, Error, Result, Value};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

use super::streaming::{self, Assemble};
use super::transport::{Call, Wire};
use super::LlmCredential;
use crate::shared::json::{items, text};

/// Between the id of a tool call and its thought signature in
/// [`ToolCall::id`]. Gemini wants the signature back with the call, and the id
/// is the only field callers hand back untouched.
const SIGNATURE: char = '|';

/// Model names keep their dashes and dots.
const MODEL: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_');

pub(super) async fn chat(call: &Call) -> Result<ChatResponse> {
    read(call, &call.post(&wire(call, "generateContent")).await?)
}

pub(super) async fn stream(call: Call) -> Result<ChatStream> {
    let response = call.open(&wire(&call, "streamGenerateContent?alt=sse")).await?;
    Ok(streaming::answer(call, response, Pieces::default(), read))
}

fn wire(call: &Call, method: &str) -> Wire {
    let base = call.endpoint.base_url.trim_end_matches('/');
    let model = call.model.strip_prefix("models/").unwrap_or(&call.model);
    let model = utf8_percent_encode(model, MODEL).to_string();
    let header = match call.endpoint.credential {
        LlmCredential::Key(_) => ("x-goog-api-key", call.credential.clone()),
        LlmCredential::GoogleAdc => ("authorization", format!("Bearer {}", call.credential)),
    };
    Wire { url: format!("{base}/models/{model}:{method}"), headers: vec![header], body: body(call) }
}

/// The chunks of a streamed answer, put together again. Each is an answer of
/// its own with the next parts; a function call is never split.
#[derive(Default)]
struct Pieces {
    parts: Vec<Value>,
    finish_reason: Value,
    usage: Value,
    model: Value,
    feedback: Value,
    begun: bool,
}

impl Assemble for Pieces {
    fn take(&mut self, mut chunk: Value) -> String {
        let kept = [
            ("usageMetadata", &mut self.usage),
            ("modelVersion", &mut self.model),
            ("promptFeedback", &mut self.feedback),
        ];
        for (field, kept) in kept {
            if !chunk[field].is_null() {
                *kept = chunk[field].take();
            }
        }
        let candidate = &chunk["candidates"][0];
        if !candidate.is_object() {
            return String::new();
        }
        self.begun = true;
        if !candidate["finishReason"].is_null() {
            self.finish_reason = candidate["finishReason"].clone();
        }
        let parts = items(&candidate["content"]["parts"]);
        self.parts.extend_from_slice(parts);
        visible(parts)
    }

    /// The counts of the last chunk are the ones that hold.
    fn ended(&self) -> bool {
        false
    }

    fn whole(&self) -> bool {
        !self.finish_reason.is_null() || !self.feedback["blockReason"].is_null()
    }

    fn finish(self) -> Value {
        let candidate = json!({"finishReason": self.finish_reason, "content": {"parts": self.parts}});
        json!({
            "candidates": if self.begun { json!([candidate]) } else { json!([]) },
            "promptFeedback": self.feedback,
            "usageMetadata": self.usage,
            "modelVersion": self.model,
        })
    }
}

/// The text of `parts` that is part of the answer.
fn visible(parts: &[Value]) -> String {
    parts.iter().filter(|p| p["thought"] != true).map(|p| text(&p["text"])).collect()
}

fn body(call: &Call) -> Value {
    let mut body = json!({
        "contents": contents(call.turns()),
        "generationConfig": {"maxOutputTokens": call.max_tokens},
    });
    let system = call.system();
    if !system.is_empty() {
        body["systemInstruction"] = json!({"parts": [{"text": system}]});
    }
    if !call.request.tools.is_empty() {
        let tool = |t: &carrier_core::ports::ToolSpec| json!({"name": t.name, "description": t.description, "parametersJsonSchema": t.input_schema});
        let tools: Value = call.request.tools.iter().map(tool).collect();
        body["tools"] = json!([{"functionDeclarations": tools}]);
    }
    if let Some(schema) = &call.request.response_schema {
        body["generationConfig"]["responseMimeType"] = json!("application/json");
        body["generationConfig"]["responseJsonSchema"] = schema.clone();
    }
    body
}

fn contents<'a>(turns: impl Iterator<Item = &'a ChatMessage>) -> Value {
    // A function response names its function; a tool message only the call id.
    let mut names: HashMap<&str, &str> = HashMap::new();
    let mut contents: Vec<(&str, Vec<Value>)> = Vec::new();
    for turn in turns {
        let text = (!turn.content.is_empty()).then(|| json!({"text": turn.content}));
        let (role, parts) = match turn.role {
            ChatRole::Assistant => {
                names.extend(turn.tool_calls.iter().map(|c| (c.id.as_str(), c.name.as_str())));
                ("model", text.into_iter().chain(turn.tool_calls.iter().map(call_part)).collect())
            }
            ChatRole::Tool => {
                let id = turn.tool_call_id.as_deref().unwrap_or_default();
                let mut response = json!({
                    "name": names.get(id).copied().unwrap_or(id),
                    "response": {"result": turn.content},
                });
                let id = id.split(SIGNATURE).next().unwrap_or_default();
                if !id.is_empty() {
                    response["id"] = json!(id);
                }
                ("user", vec![json!({"functionResponse": response})])
            }
            _ => ("user", text.into_iter().collect::<Vec<_>>()),
        };
        match contents.last_mut() {
            _ if parts.is_empty() => {}
            Some((last, all)) if *last == role => all.extend(parts),
            _ => contents.push((role, parts)),
        }
    }
    contents.into_iter().map(|(role, parts)| json!({"role": role, "parts": parts})).collect()
}

fn call_part(call: &ToolCall) -> Value {
    let (id, signature) = call.id.split_once(SIGNATURE).unwrap_or((&call.id, ""));
    let mut function = json!({"name": call.name, "args": call.arguments});
    if !id.is_empty() {
        function["id"] = json!(id);
    }
    let mut part = json!({"functionCall": function});
    if !signature.is_empty() {
        part["thoughtSignature"] = json!(signature);
    }
    part
}

fn read(call: &Call, answer: &Value) -> Result<ChatResponse> {
    let candidate = &answer["candidates"][0];
    if !candidate.is_object() {
        let why = text(&answer["promptFeedback"]["blockReason"]);
        let why = if why.is_empty() {
            "the answer has no candidates".into()
        } else {
            format!("the prompt was blocked: {why}")
        };
        return Err(call.error(Error::Upstream, &why));
    }
    let parts = items(&candidate["content"]["parts"]);
    let calls: Vec<_> = parts
        .iter()
        .filter(|part| part["functionCall"].is_object())
        .enumerate()
        .map(|(index, part)| {
            let function = &part["functionCall"];
            let id = function["id"].as_str().map_or_else(|| format!("call-{index}"), str::to_owned);
            let id = match part["thoughtSignature"].as_str() {
                Some(signature) => format!("{id}{SIGNATURE}{signature}"),
                None => id,
            };
            let arguments = if function["args"].is_object() { function["args"].clone() } else { json!({}) };
            ToolCall { id, name: text(&function["name"]), arguments }
        })
        .collect();
    let content = visible(parts);
    let reason = text(&candidate["finishReason"]);
    match reason.as_str() {
        "" | "STOP" => {}
        "MAX_TOKENS" if calls.is_empty() => {}
        "MAX_TOKENS" => return Err(call.cut_tool_call()),
        // SAFETY, RECITATION, MALFORMED_FUNCTION_CALL, …
        _ => return Err(call.error(Error::Upstream, &format!("the model stopped without an answer: {reason}"))),
    }
    let count = |field: &str| answer["usageMetadata"][field].as_u64().unwrap_or_default();
    let cached = count("cachedContentTokenCount");
    let usage = Usage {
        input_tokens: count("promptTokenCount").saturating_sub(cached),
        output_tokens: count("candidatesTokenCount") + count("thoughtsTokenCount"),
        cache_read_tokens: cached,
        cache_write_tokens: 0,
        cost_usd: 0.0,
    };
    Ok(call.response(content, calls, usage, &answer["modelVersion"]))
}

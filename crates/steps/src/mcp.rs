use std::sync::Arc;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use carrier_core::ports::McpTools;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo};
use carrier_core::{Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeOutcome};
use serde::Deserialize;

use crate::outcome::{Outcome, Output};
use crate::{fields, template};

/// Characters of a tool's answer kept in state.
const MAX_RESULT_CHARS: usize = 4000;

/// `mcp`: one call of one MCP tool, without an LLM.
pub struct Mcp {
    tools: Arc<dyn McpTools>,
}

impl Mcp {
    pub fn new(tools: Arc<dyn McpTools>) -> Self {
        Self { tools }
    }
}

#[derive(Debug, Deserialize)]
struct Config {
    tool: String,
    #[serde(default, deserialize_with = "fields::object")]
    tool_input: Object,
}

#[async_trait]
impl StepType for Mcp {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "mcp", label: "MCP Tool", integration: None, trigger: false }
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let config: Config = step.parse()?;
        if config.tool.trim().is_empty() {
            return Err(Error::Invalid(format!("step '{}' (type=mcp): needs a `tool`", step.id)));
        }
        Ok(Arc::new(McpNode {
            // Without an `output_key` a failure is written under `error`.
            output: Output::or(step, "error".into()),
            has_key: step.output_key.as_deref().is_some_and(|k| !k.is_empty()),
            config,
            tools: Arc::clone(&self.tools),
        }))
    }
}

struct McpNode {
    output: Output,
    has_key: bool,
    config: Config,
    tools: Arc<dyn McpTools>,
}

#[async_trait]
impl Node for McpNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        let tool = &self.config.tool;
        let mut arguments = Object::new();
        for (name, value) in &self.config.tool_input {
            // Rendered as a text, not as the list or object it may name.
            let value = match value {
                Value::String(text) => Value::String(template::text(text, &ctx.state)),
                other => other.clone(),
            };
            if value.is_null() || value == "" {
                tracing::warn!(
                    run = ctx.run_id,
                    step = self.output.step,
                    tool,
                    argument = name,
                    "empty MCP argument: its template key may be missing from state"
                );
            }
            arguments.insert(name.clone(), value);
        }
        let error = match self.tools.call(tool, arguments).await {
            Ok(result) if result["isError"] != true => {
                let text = cut(text_of(&result));
                let mut update =
                    Object::from_iter([(format!("_mcp_output_{}", self.output.step), text.clone().into())]);
                if self.has_key {
                    update.insert(self.output.key.clone(), text.into());
                }
                return Ok(NodeOutcome::Done(update));
            }
            Ok(result) => Error::Upstream(format!("Error calling '{tool}': {}", cut(text_of(&result)))),
            Err(Error::NotFound(_)) => Error::NotFound(format!("MCP tool '{tool}' not available")),
            Err(Error::Unavailable(why)) => Error::Unavailable(format!("Error calling '{tool}': {why}")),
            Err(error) => Error::Upstream(format!("Error calling '{tool}': {error}")),
        };
        let update = self.output.update(error.to_string());
        self.output.failed_with(&ctx, error, update)
    }
}

/// The readable part of a tool result: texts as they are, text attachments
/// decoded, anything binary as a placeholder.
pub fn text_of(result: &Value) -> String {
    let blocks = result["content"].as_array().map(Vec::as_slice).unwrap_or_default();
    if blocks.is_empty() {
        return match result.get("structuredContent") {
            Some(content) if !content.is_null() => content.to_string(),
            _ => String::new(),
        };
    }
    blocks.iter().map(block_text).collect::<Vec<_>>().join("\n")
}

fn block_text(block: &Value) -> String {
    if block["type"] == "text" {
        return block["text"].as_str().unwrap_or_default().to_owned();
    }
    let file = if block["resource"].is_object() { &block["resource"] } else { block };
    let mime = file["mimeType"].as_str().unwrap_or("unknown");
    if let Some(text) = file["text"].as_str() {
        return format!("[attachment: {mime}]\n{text}");
    }
    if !mime.starts_with("text/") {
        return format!("[binary file attachment: {mime}]");
    }
    let data = file["blob"].as_str().or_else(|| file["data"].as_str()).unwrap_or_default();
    if data.is_empty() {
        return format!("[attachment: {mime} — no content]");
    }
    let text = match BASE64.decode(data) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => data.to_owned(),
    };
    format!("[attachment: {mime}]\n{text}")
}

fn cut(text: String) -> String {
    let length = text.chars().count();
    if length <= MAX_RESULT_CHARS {
        return text;
    }
    let kept: String = text.chars().take(MAX_RESULT_CHARS).collect();
    format!("{kept}\n[truncated — {} chars omitted]", length - MAX_RESULT_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use carrier_core::json;

    #[test]
    fn text_attachments_are_decoded_and_binary_ones_named() {
        let result = json!({"content": [
            {"type": "text", "text": "hello"},
            {"type": "resource", "resource": {"uri": "f", "mimeType": "text/html", "blob": BASE64.encode("<b>ä</b>")}},
            {"type": "resource", "resource": {"uri": "f", "mimeType": "text/plain", "text": "plain"}},
            {"type": "image", "mimeType": "image/png", "data": "AAAA"},
            {"type": "resource", "resource": {"uri": "f", "mimeType": "text/plain"}},
        ]});
        assert_eq!(
            text_of(&result),
            "hello\n[attachment: text/html]\n<b>ä</b>\n[attachment: text/plain]\nplain\n[binary file attachment: \
             image/png]\n[attachment: text/plain — no content]"
        );
        assert_eq!(text_of(&json!({"structuredContent": {"a": 1}})), "{\"a\":1}");
    }

    #[test]
    fn long_answers_are_cut() {
        let text = cut("ä".repeat(4100));
        assert!(text.ends_with("\n[truncated — 100 chars omitted]"));
        assert_eq!(cut("short".into()), "short");
    }
}

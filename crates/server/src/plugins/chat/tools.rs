//! What the assistant can do: the management tools, asking the user, the
//! operations of data sources and the tools of the connected MCP servers.

use std::sync::{Arc, LazyLock};

use carrier_auth::grants::{DatasourceGrant, Envelope};
use carrier_core::ports::{ToolCall, ToolSpec};
use carrier_core::{json, Object, Result, Value};
use carrier_datasources::service::ToolAnswer;
use carrier_net::mask::masker;
use carrier_steps::mcp_result_text;

use crate::plugins::management::{Ctx, Toolbox};

/// Ends the turn until the user answered.
pub const ASK_USER: &str = "ask_user";

/// How the names of data source tools begin. The `datasources` server among
/// the MCP servers would call every source there is, as carrier.
const SOURCE_TOOLS: &str = "ds_";

/// Characters of one result a model gets to see.
const RESULT_CHARS: usize = 100_000;

static ASK: LazyLock<ToolSpec> = LazyLock::new(|| ToolSpec {
    name: ASK_USER.into(),
    description: "Pause and ask the user clarifying questions before proceeding.\n\nUse this only when you genuinely \
                  cannot act without more information. Ask 1-3 focused questions."
        .into(),
    input_schema: json!({
        "type": "object",
        "properties": {
            "questions": {
                "type": "array",
                "items": { "type": "string" },
                "description": "List of questions to ask the user.",
            },
        },
        "required": ["questions"],
    }),
});

/// The tools of one turn, each run with the permissions of the caller.
#[derive(Clone)]
pub struct Tools {
    pub toolbox: Arc<Toolbox>,
    pub ctx: Ctx,
}

impl Tools {
    /// Those operations of data sources the caller may see.
    async fn grant(&self) -> Result<DatasourceGrant> {
        let sources = self.ctx.app.sources.scoped().list(&self.ctx.caller).await?;
        let operations = |source: &carrier_datasources::model::DataSourceDefinition| {
            (source.id.clone(), source.operations.iter().map(|op| op.name.clone()).collect())
        };
        let envelope = Envelope { agent_id: "chat-agent".into(), ..Envelope::default() };
        Ok(DatasourceGrant { envelope, grants: sources.iter().map(operations).collect() })
    }

    /// What there is now: servers and sources come and go while carrier runs.
    /// Of two tools with one name the first is used.
    pub async fn specs(&self) -> Result<Vec<ToolSpec>> {
        let mut specs = self.toolbox.specs();
        specs.push(ASK.clone());
        specs.extend(self.ctx.app.source_tools.list(Some(&self.grant().await?)).await?);
        let connected = self.ctx.app.mcp.list().await.unwrap_or_else(|error| {
            tracing::warn!(%error, "the chat goes on without the tools of the MCP servers");
            Vec::new()
        });
        for tool in connected {
            if !tool.name.starts_with(SOURCE_TOOLS) && !specs.iter().any(|known| known.name == tool.name) {
                specs.push(tool);
            }
        }
        Ok(specs)
    }

    /// Run a call. Whatever goes wrong is told to the model, which can try
    /// something else.
    pub async fn call(&self, call: &ToolCall) -> String {
        let arguments = match &call.arguments {
            Value::Object(arguments) => arguments.clone(),
            Value::Null => Object::new(),
            _ => return format!("Error: the arguments of {} must be an object", call.name),
        };
        if self.toolbox.has(&call.name) {
            return cut(self.toolbox.call(self.ctx.clone(), &call.name, arguments).await.text);
        }
        tracing::info!(tool = call.name, "the chat calls a tool");
        let text = self.elsewhere(&call.name, arguments).await.unwrap_or_else(|error| format!("Error: {error}"));
        cut(masker().mask_text(&text))
    }

    async fn elsewhere(&self, name: &str, arguments: Object) -> Result<String> {
        if !name.starts_with(SOURCE_TOOLS) {
            return Ok(mcp_result_text(&self.ctx.app.mcp.call(name, arguments).await?));
        }
        Ok(match self.ctx.app.source_tools.call(Some(&self.grant().await?), name, arguments).await? {
            ToolAnswer::Json(value) => value.to_string(),
            ToolAnswer::Image { metadata, mime_type, .. } => format!("{metadata}\n[image: {mime_type}]"),
        })
    }
}

fn cut(text: String) -> String {
    match text.char_indices().nth(RESULT_CHARS) {
        Some((end, _)) => format!("{}… [cut; {} characters in total]", &text[..end], text.chars().count()),
        None => text,
    }
}

/// The questions of a call of [`ASK_USER`].
pub fn questions(call: &ToolCall) -> Option<Vec<String>> {
    let questions: Vec<String> = serde_json::from_value(call.arguments["questions"].clone()).ok()?;
    (!questions.is_empty()).then_some(questions)
}

//! What the assistant can do: the management tools, asking the user, the
//! operations of data sources and the tools of the connected MCP servers.

use std::sync::{Arc, LazyLock};

use carrier_auth::grants::{BrainGrant, DatasourceGrant, Envelope, GrantedBrain};
use carrier_core::model::Permission;
use carrier_core::ports::{ToolCall, ToolSpec};
use carrier_core::{json, Object, Result, Value};
use carrier_datasources::service::ToolAnswer;
use carrier_integrations::gbrain::{reads_memory, BrainSession};
use carrier_integrations::mcp::McpService;
use carrier_net::mask::masker;
use carrier_steps::mcp_result_text;

use super::allowed::Allowed;
use super::work::{self, Work};
use crate::drafts::{changes, Draft};
use crate::plugins::management::{Ctx, Toolbox};

/// Ends the turn until the user answered.
pub const ASK_USER: &str = "ask_user";

/// How the names of data source tools begin. The `datasources` server among
/// the MCP servers would call every source there is, as carrier.
pub(super) const SOURCE_TOOLS: &str = "ds_";

/// Who the chat is for the services it calls.
const AGENT: &str = "chat-agent";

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

/// What the tools are used for.
#[derive(Clone)]
pub enum Purpose {
    /// The chat without sessions.
    Page,
    Session(Work),
    /// To tell what came of a work. Nobody wrote anything, and what agents say
    /// must not make the assistant do something: it can only read on.
    Telling,
}

/// What it can use for [`Purpose::Telling`].
const READING: [&str; 2] = ["get_run", "list_runs"];

/// The tools of one turn, each run with the permissions of the caller.
#[derive(Clone)]
pub struct Tools {
    pub toolbox: Arc<Toolbox>,
    pub ctx: Ctx,
    pub allowed: Allowed,
    pub purpose: Purpose,
}

/// The tools that change a draft, see [`crate::drafts`].
const EDITING: [&str; 2] = ["create_workflow", "update_workflow"];
/// Their argument for people who watch.
const MESSAGE: &str = "message";
const MESSAGE_CHARS: usize = 200;

/// What came of a call.
pub struct Called {
    pub text: String,
    pub is_failed: bool,
    /// The change it made to a draft, as an event.
    pub drafted: Option<Value>,
}

impl Called {
    /// `why` may quote the model or a server.
    pub fn failed(why: &str) -> Self {
        Self { text: format!("Error: {}", masker().mask_text(why)), is_failed: true, drafted: None }
    }
}

/// Let one of [`EDITING`] take a [`MESSAGE`].
fn add_message(spec: &mut ToolSpec) {
    spec.input_schema["properties"][MESSAGE] = json!({
        "type": "string",
        "description": "What this change does, in at most ten words, e.g. 'Add a step that resolves the ticket'. Shown \
                        to the user on the canvas.",
    });
}

impl Tools {
    /// Those operations of data sources the caller may see.
    async fn grant(&self) -> Result<DatasourceGrant> {
        let sources = self.ctx.app.sources.scoped().list(&self.ctx.caller).await?;
        let operations = |source: &carrier_datasources::model::DataSourceDefinition| {
            (source.id.clone(), source.operations.iter().map(|op| op.name.clone()).collect())
        };
        let envelope = Envelope { agent_id: AGENT.into(), ..Envelope::default() };
        Ok(DatasourceGrant { envelope, grants: sources.iter().map(operations).collect() })
    }

    /// The shared memory, to read: that of the caller's team if it has one, else
    /// the global one. `None` without gbrain.
    async fn memory(&self) -> Option<BrainSession> {
        if !self.ctx.caller.has(Permission::Read) {
            return None;
        }
        let brains = self.ctx.links.support.get()?.brains.as_ref()?;
        let team_id = self.ctx.caller.subject().and_then(|subject| subject.team.as_ref()).map(|(id, _)| id.clone());
        if !brains.serves(team_id.as_deref()).await {
            return None;
        }
        let envelope = Envelope { agent_id: AGENT.into(), ..Envelope::default() };
        let access = GrantedBrain::Read;
        let grant = BrainGrant { envelope, access, team_id: team_id.unwrap_or_default(), ..BrainGrant::default() };
        Some(BrainSession::new(Arc::clone(brains), grant))
    }

    async fn memory_specs(&self) -> Result<Vec<ToolSpec>> {
        let Some(memory) = self.memory().await else { return Ok(Vec::new()) };
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let spec = |mut tool: Value| ToolSpec {
            name: text(&tool["name"]),
            description: text(&tool["description"]),
            input_schema: tool["inputSchema"].take(),
        };
        Ok(memory.list_tools().await?.into_iter().map(spec).collect())
    }

    /// What there is now: servers and sources come and go while carrier runs.
    /// Of two tools with one name the first is used.
    pub async fn specs(&self) -> Result<Vec<ToolSpec>> {
        let mut specs = self.toolbox.specs();
        for spec in specs.iter_mut().filter(|spec| EDITING.contains(&spec.name.as_str())) {
            add_message(spec);
        }
        specs.push(ASK.clone());
        specs.extend(work::specs());
        specs.extend(self.ctx.app.source_tools.list(Some(&self.grant().await?)).await?);
        specs.extend(self.memory_specs().await?);
        let connected = self.ctx.app.mcp.list().await.unwrap_or_else(|error| {
            tracing::warn!(%error, "the chat goes on without the tools of the MCP servers");
            Vec::new()
        });
        for tool in connected {
            if !tool.name.starts_with(SOURCE_TOOLS) && !specs.iter().any(|known| known.name == tool.name) {
                specs.push(tool);
            }
        }
        specs.retain(|spec| self.may(&spec.name));
        Ok(specs)
    }

    pub(super) fn may(&self, tool: &str) -> bool {
        let fits = match &self.purpose {
            Purpose::Page => !work::is_tool(tool),
            Purpose::Session(work) => !work::is_tool(tool) || work.may(&self.ctx.caller, tool),
            Purpose::Telling => READING.contains(&tool),
        };
        fits && self.allowed.tool(tool, &*self.ctx.app.mcp)
    }

    /// Run a call. Whatever goes wrong is told to the model, which can try
    /// something else.
    pub async fn call(&self, call: &ToolCall) -> Called {
        // Models call tools they were not told about, too.
        if !self.may(&call.name) {
            let why = match self.purpose {
                Purpose::Telling => "tell the user what came of the work; they say what happens next".to_owned(),
                _ => format!("an administrator does not allow {} in the chat of this user", call.name),
            };
            return Called::failed(&why);
        }
        if let (Purpose::Session(work), true) = (&self.purpose, work::is_tool(&call.name)) {
            return match work.call(&self.ctx, call).await {
                Ok(text) => Called { text, is_failed: false, drafted: None },
                Err(error) => Called::failed(&error.to_string()),
            };
        }
        if !EDITING.contains(&call.name.as_str()) {
            return self.run(call).await;
        }
        let before = self.drafts().await;
        let called = self.run(call).await;
        let after = self.drafts().await;
        let old = |draft: &Draft| before.iter().find(|old| old.id == draft.id).cloned();
        let new = after.into_iter().find(|draft| old(draft).is_none_or(|old| old.updated_at != draft.updated_at));
        let Some(draft) = new else { return called };
        let old = old(&draft);
        Called { drafted: Some(self.drafted(call, old, draft).await), ..called }
    }

    async fn drafts(&self) -> Vec<Draft> {
        self.ctx.app.drafts.of(&self.ctx.caller).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "what the chat drafts cannot be shown");
            Vec::new()
        })
    }

    /// Tell those who watch what became of `old`.
    async fn drafted(&self, call: &ToolCall, old: Option<Draft>, draft: Draft) -> Value {
        let before = match old {
            Some(old) => old.definition,
            None => {
                let live = self.ctx.app.workflows.find(&self.ctx.caller, &draft.workflow_id).await.ok().flatten();
                live.and_then(|live| crate::drafts::definition_of(&live).ok()).unwrap_or_default()
            }
        };
        let changes = changes(&before, &draft.definition);
        let said = call.arguments[MESSAGE].as_str().map(str::trim).filter(|text| !text.is_empty());
        // Masked before it is cut: nobody recognizes half a secret.
        let said = said.map(|text| masker().mask_text(text).chars().take(MESSAGE_CHARS).collect::<String>());
        let message = said.unwrap_or_else(|| summary(&changes));
        if let Err(error) = self.ctx.app.drafts.note(&draft, message.clone()).await {
            tracing::warn!(%error, "a message about a draft was not kept");
        }
        json!({
            "type": "workflow_draft",
            "workflow_id": draft.workflow_id,
            "is_new": draft.is_new,
            "revision": draft.revision,
            "message": message,
            "changes": changes,
            "definition": draft.definition,
        })
    }

    async fn run(&self, call: &ToolCall) -> Called {
        let arguments = match &call.arguments {
            Value::Object(arguments) => arguments.clone(),
            Value::Null => Object::new(),
            _ => return Called::failed(&format!("the arguments of {} must be an object", call.name)),
        };
        if self.toolbox.has(&call.name) {
            let answer = self.toolbox.call(self.ctx.clone(), &call.name, arguments).await;
            return Called { text: cut(answer.text), is_failed: answer.is_error, drafted: None };
        }
        tracing::info!(tool = call.name, "the chat calls a tool");
        match self.elsewhere(&call.name, arguments).await {
            Ok(text) => Called { text: cut(masker().mask_text(&text)), is_failed: false, drafted: None },
            Err(error) => Called::failed(&cut(masker().mask_text(&error.to_string()))),
        }
    }

    async fn elsewhere(&self, name: &str, arguments: Object) -> Result<String> {
        if reads_memory(name) {
            if let Some(memory) = self.memory().await {
                return Ok(mcp_result_text(&memory.call_tool(name, arguments).await?));
            }
        }
        if !name.starts_with(SOURCE_TOOLS) {
            return Ok(mcp_result_text(&self.ctx.app.mcp.call(name, arguments).await?));
        }
        Ok(match self.ctx.app.source_tools.call(Some(&self.grant().await?), name, arguments).await? {
            ToolAnswer::Json(value) => value.to_string(),
            ToolAnswer::Image { metadata, mime_type, .. } => format!("{metadata}\n[image: {mime_type}]"),
        })
    }
}

/// The changes in a few words, when the model has none for them.
fn summary(changes: &[Value]) -> String {
    let named = |what: &str| -> Vec<&str> {
        let of_steps = changes.iter().filter(|change| change["change"] == what);
        of_steps.filter_map(|change| change["step_id"].as_str()).collect()
    };
    let part = |(what, verb): (&str, &str)| {
        let steps = named(what);
        (!steps.is_empty()).then(|| format!("{verb} {}", steps.join(", ")))
    };
    let parts: Vec<String> =
        [("added", "Add"), ("changed", "Change"), ("removed", "Remove")].into_iter().filter_map(part).collect();
    if parts.is_empty() {
        "Change the settings".into()
    } else {
        parts.join("; ").chars().take(MESSAGE_CHARS).collect()
    }
}

fn cut(text: String) -> String {
    match text.char_indices().nth(RESULT_CHARS) {
        Some((end, _)) => format!("{}… [cut; {} characters in total]", &text[..end], text.chars().count()),
        None => text,
    }
}

/// The questions of a call of [`ASK_USER`], without secrets: they are shown, and
/// stored with their answers.
pub fn questions(call: &ToolCall) -> Option<Vec<String>> {
    let questions: Vec<String> = serde_json::from_value(call.arguments["questions"].clone()).ok()?;
    (!questions.is_empty()).then(|| questions.iter().map(|text| masker().mask_text(text)).collect())
}

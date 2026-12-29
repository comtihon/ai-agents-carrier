//! `/mcp/management`: carrier's own API as tools, for the assistants of
//! people. The chat agent gives its model the same tools.
//!
//! Every tool runs as the caller. A static key and a signed-in user get what
//! they would get from the REST API, which most tools call in-process.

mod agents;
mod approvals;
mod audit;
mod bindings;
mod catalogue;
mod compute;
mod concurrency;
mod events;
mod grants;
mod messages;
mod people;
mod pools;
mod repos;
mod resolve;
mod run_control;
mod run_data;
mod runners;
mod runs;
mod scripts;
mod setups;
mod sharing;
mod sources;
mod tool;
mod workflow_draft;
mod workflow_edit;
mod workflows;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use axum::extract::Request;
use axum::http::{header, StatusCode};
use carrier_core::ports::ToolSpec;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::mask::masker;

use crate::app::{Base, Extensions, Plugin, Services};
use crate::http::{header_text, Admitted, ApiError, InProcess, McpServer, Proof, Routes, ToolService};
use crate::plugins::Links;
use catalogue::catalogue;
use tool::{Stop, Tool};

pub(super) use runs::STARTED;
pub use tool::{Ctx, Surface};

/// Every tool, by name.
pub struct Toolbox(HashMap<&'static str, Tool>);

/// The tools by what they are about. The names are for the settings of the
/// chat: a stored one must not lose its meaning.
fn areas() -> Vec<(&'static str, Vec<Tool>)> {
    vec![
        ("workflows", workflows::tools()),
        ("workflows", workflow_edit::tools()),
        ("runs", runs::tools()),
        ("runs", run_control::tools()),
        ("run_data", run_data::tools()),
        ("approvals", approvals::tools()),
        ("agents", agents::tools()),
        ("runtimes", runners::tools()),
        ("runtimes", pools::tools()),
        ("concurrency", concurrency::tools()),
        ("datasources", sources::tools()),
        ("sheet_bindings", bindings::tools()),
        ("sheet_bindings", compute::tools()),
        ("scripts", scripts::tools()),
        ("integrations", setups::tools()),
        ("events", events::tools()),
        ("messages", messages::tools()),
        ("teams", people::tools()),
        ("sharing", sharing::tools()),
        ("grants", grants::tools()),
        ("repositories", repos::tools()),
    ]
}

static GROUPS: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    let areas = areas().into_iter();
    areas.flat_map(|(group, tools)| tools.into_iter().map(move |tool| (tool.name, group))).collect()
});

/// What the tool `name` is about.
pub(super) fn group_of(name: &str) -> Option<&'static str> {
    GROUPS.get(name).copied()
}

impl Default for Toolbox {
    fn default() -> Self {
        Self(areas().into_iter().flat_map(|(_, tools)| tools).map(|tool| (tool.name, tool)).collect())
    }
}

/// What came of a call.
pub struct Answer {
    pub text: String,
    pub is_error: bool,
}

impl Toolbox {
    /// What a model is told about the tools.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let spec = |entry: &catalogue::Entry| ToolSpec {
            name: entry.name.clone(),
            description: entry.description.clone(),
            input_schema: entry.input_schema.clone(),
        };
        catalogue().tools.iter().map(spec).collect()
    }

    /// Whether carrier has a tool of this name.
    pub fn has(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    /// Run a tool as the caller of `ctx`. Every call leaves a line in the log.
    pub async fn call(&self, ctx: Ctx, name: &str, arguments: Object) -> Answer {
        let line = audit::Line::begin(&ctx, name, &arguments);
        let outcome = self.run(ctx, name, arguments).await;
        let (text, is_error) = match outcome {
            Ok(text) | Err(Stop::Say(text)) => {
                line.answered(&text);
                (text, false)
            }
            Err(Stop::Failed(error)) => {
                line.failed(&error);
                (format!("Error executing tool {name}: {error}"), true)
            }
        };
        Answer { text: masker().mask_text(&text), is_error }
    }

    async fn run(&self, ctx: Ctx, name: &str, arguments: Object) -> tool::Outcome {
        let (Some(tool), Some(entry)) = (self.0.get(name), catalogue().get(name)) else {
            return Err(Stop::Failed(Error::NotFound(format!("Unknown tool: {name}"))));
        };
        if !ctx.caller.has(tool.permission) {
            let permission = json!(tool.permission);
            return tool::say(format!(
                "Not permitted: this operation requires the '{}' permission and the calling identity does not hold a \
                 role that grants it.",
                permission.as_str().unwrap_or_default()
            ));
        }
        let arguments = entry.complete(arguments).map_err(Stop::Failed)?;
        tool.run(ctx, arguments).await
    }
}

/// The tools for the caller of one request.
struct Granted {
    toolbox: Arc<Toolbox>,
    ctx: Ctx,
}

#[async_trait]
impl ToolService for Granted {
    async fn list(&self) -> Result<Vec<ToolSpec>> {
        Ok(self.toolbox.specs())
    }

    async fn call(&self, tool: &str, arguments: Object) -> Result<Vec<Value>> {
        let answer = self.toolbox.call(self.ctx.clone(), tool, arguments).await;
        if answer.is_error {
            return Err(Error::BadRequest(answer.text));
        }
        Ok(vec![json!({ "type": "text", "text": answer.text })])
    }

    fn output_schema(&self, tool: &str) -> Option<Value> {
        catalogue().get(tool).map(|entry| entry.output_schema.clone())
    }
}

/// Serves `/mcp/management` unless `MANAGEMENT_MCP_ENABLED` is off.
pub struct ManagementPlugin {
    toolbox: Arc<Toolbox>,
    links: Arc<Links>,
}

impl ManagementPlugin {
    pub fn new(toolbox: Arc<Toolbox>, links: Arc<Links>) -> Self {
        Self { toolbox, links }
    }
}

/// The routes of the API, for a request that came in through the router.
pub(super) fn inside(request: &Request) -> Result<InProcess, ApiError> {
    let found = request.extensions().get::<InProcess>().cloned();
    found.ok_or_else(|| Error::internal("a request did not come through the router of the process").into())
}

async fn serve(
    toolbox: Arc<Toolbox>,
    links: Arc<Links>,
    app: Arc<Services>,
    request: Request,
) -> Result<Admitted, ApiError> {
    let authorization = header_text(request.headers(), header::AUTHORIZATION.as_str());
    let caller = app.authenticator.management(authorization).await.map_err(|error| match error {
        Error::Unauthorized(_) => ApiError::status(StatusCode::UNAUTHORIZED, "Missing or invalid Authorization header"),
        other => other.into(),
    })?;
    let proof = Proof::caller(&caller);
    let hosts = app.settings.mcp.management_allowed_hosts.clone().unwrap_or_default();
    let server = McpServer { name: "management", instructions: &catalogue().instructions, hosts };
    let ctx = Ctx { inside: inside(&request)?, links, app, caller, surface: Surface::Mcp };
    Ok(proof.admit(server.answer(Arc::new(Granted { toolbox, ctx }), request).await))
}

#[async_trait]
impl Plugin for ManagementPlugin {
    async fn extend(&self, base: &Base) -> Result<Extensions> {
        if !base.settings.mcp.management_enabled {
            return Ok(Extensions::default());
        }
        let (toolbox, links) = (Arc::clone(&self.toolbox), Arc::clone(&self.links));
        let serve = move |app, request| serve(Arc::clone(&toolbox), Arc::clone(&links), app, request);
        let routes = Routes::default().open_mcp("/mcp/management", serve);
        Ok(Extensions { routes, ..Extensions::default() })
    }
}

//! `/mcp/brain`: the shared memory as tools, for agents that hold a grant.

use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use axum::http::{header, StatusCode};
use carrier_auth::bearer;
use carrier_auth::grants::{BrainGrant, SignedGrant};
use carrier_core::ports::ToolSpec;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_integrations::gbrain::BrainSession;
use carrier_integrations::mcp::McpService;

use super::parts_of;
use crate::app::Services;
use crate::http::{header_text, Admitted, ApiError, McpServer, Proof, Routes, ToolService};
use crate::routes::mcp::check_sender;

pub(super) fn routes() -> Routes {
    Routes::default().open_mcp("/mcp/brain", serve)
}

struct Memory(BrainSession);

#[async_trait]
impl ToolService for Memory {
    async fn list(&self) -> Result<Vec<ToolSpec>> {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let spec = |mut tool: Value| ToolSpec {
            name: text(&tool["name"]),
            description: text(&tool["description"]),
            input_schema: tool["inputSchema"].take(),
        };
        Ok(self.0.list_tools().await?.into_iter().map(spec).collect())
    }

    async fn call(&self, tool: &str, arguments: Object) -> Result<Vec<Value>> {
        let mut result = self.0.call_tool(tool, arguments).await?;
        let content = match result["content"].take() {
            Value::Array(content) => content,
            _ => Vec::new(),
        };
        if result["isError"] == true {
            let why = content.iter().filter_map(|block| block["text"].as_str()).collect::<Vec<_>>().join("\n");
            return Err(Error::Upstream(why));
        }
        Ok(content)
    }
}

/// A grant is the only credential. There is no key, and signed-in users have
/// no use for it.
async fn serve(app: Arc<Services>, request: Request) -> Result<Admitted, ApiError> {
    let parts = parts_of(&request)?;
    if !parts.brains.any_configured().await {
        return Err(Error::NotFound("Not Found".into()).into());
    }
    let presented = bearer(header_text(request.headers(), header::AUTHORIZATION.as_str()));
    let key = app.settings.brain_grant_key().map(|key| key.expose());
    let grant = presented
        .and_then(|token| BrainGrant::verify(token, key))
        .ok_or_else(|| ApiError::status(StatusCode::UNAUTHORIZED, "Missing or invalid Authorization header"))?;
    let (head, body) = request.into_parts();
    let record = json!({ "workflow_id": grant.workflow_id, "access": grant.access });
    check_sender(&app, "brain_audit", &grant.envelope, record, &head).await?;
    let server = McpServer {
        name: "brain",
        instructions: "Shared company memory (gbrain). Search and read what the company knows; when granted write \
                       access, record new knowledge under the carrier's write namespace (named in your instructions).",
        hosts: app.settings.agent_mcp_allowed_hosts(),
    };
    let proof = Proof::grant(&grant);
    let tools = Arc::new(Memory(BrainSession::new(Arc::clone(&parts.brains), grant)));
    Ok(proof.admit(server.answer(tools, Request::from_parts(head, body)).await))
}

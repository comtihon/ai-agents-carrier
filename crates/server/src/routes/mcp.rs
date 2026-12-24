//! `/mcp/datasources`: data source operations as tools, for spawned agents
//! and for carrier's own MCP client.

use std::net::SocketAddr;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{ConnectInfo, Request};
use axum::http::request::Parts;
use axum::http::{header, StatusCode};
use carrier_auth::bearer;
use carrier_auth::grants::{DatasourceGrant, Envelope, SignedGrant};
use carrier_auth::identity::{public_url, Presented, POD_TOKEN_HEADER, PROOF_HEADER};
use carrier_core::ports::ToolSpec;
use carrier_core::{json, Object, Result, Value};
use carrier_datasources::service::{AgentTools, ToolAnswer};

use crate::app::Services;
use crate::http::{header_text, Admitted, ApiError, McpServer, Proof, Routes, ToolService};

pub fn routes() -> Routes {
    Routes::default().open_mcp("/mcp/datasources", serve)
}

/// The tools of one request: all of them, or those of a grant.
struct Granted {
    tools: AgentTools,
    grant: Option<DatasourceGrant>,
}

#[async_trait]
impl ToolService for Granted {
    async fn list(&self) -> Result<Vec<ToolSpec>> {
        self.tools.list(self.grant.as_ref()).await
    }

    async fn call(&self, tool: &str, arguments: Object) -> Result<Vec<Value>> {
        let text = |value: Value| json!({ "type": "text", "text": value.to_string() });
        Ok(match self.tools.call(self.grant.as_ref(), tool, arguments).await? {
            ToolAnswer::Json(value) => vec![text(value)],
            ToolAnswer::Image { metadata, mime_type, data_base64 } => {
                vec![text(metadata), json!({ "type": "image", "data": data_base64, "mimeType": mime_type })]
            }
        })
    }
}

/// Whether carrier itself is calling. A proxy on the same machine names the
/// client it calls for.
fn from_this_machine(request: &Request) -> bool {
    let peer = request.extensions().get::<ConnectInfo<SocketAddr>>();
    peer.is_some_and(|peer| peer.0.ip().to_canonical().is_loopback())
        && !request.headers().contains_key("x-forwarded-for")
}

fn unauthorized() -> ApiError {
    ApiError::status(StatusCode::UNAUTHORIZED, "Missing or invalid Authorization header")
}

/// The static key gives every tool, a grant the tools it names. Without a
/// key and without user sign-in the endpoint is as open as the rest of the
/// API, but a grant still restricts whoever presents it.
fn authenticate(app: &Services, request: &Request) -> Result<(Proof, Option<DatasourceGrant>), ApiError> {
    let presented = header_text(request.headers(), header::AUTHORIZATION.as_str());
    let settings = &app.settings.mcp;
    // An empty key admits nobody; it must not open the endpoint.
    let key = settings.datasources_api_key.as_ref().map(|key| key.expose().trim());
    if let Some(proof) = key.and_then(|key| Proof::key(key, presented)) {
        if !settings.datasources_api_key_loopback_only || from_this_machine(request) {
            return Ok((proof, None));
        }
        tracing::warn!("/mcp/datasources: the static key was presented from another machine and refused");
    }
    let signing_key = app.settings.datasource_grant_key().map(|key| key.expose());
    let grant = bearer(presented)
        .filter(|token| DatasourceGrant::looks_like(token))
        .and_then(|token| DatasourceGrant::verify(token, signing_key));
    match grant {
        Some(grant) => Ok((Proof::grant(&grant), Some(grant))),
        None if key.is_none() && !app.datasources_key_unusable && !app.settings.oauth.enabled => {
            Ok((Proof::public("neither a key nor user sign-in is configured"), None))
        }
        None => Err(unauthorized()),
    }
}

/// Whether the agent that holds a grant is the one it was made for. Every
/// request leaves a line in the log: `label`, then who asked and `record`,
/// what the grant allows.
pub(crate) async fn check_sender(
    app: &Services,
    label: &str,
    grant: &Envelope,
    mut record: Value,
    request: &Parts,
) -> Result<(), ApiError> {
    let headers = &request.headers;
    let header_of = |name: &str| header_text(headers, name);
    let url = public_url(|name| header_of(name).map(str::to_owned), "http", request.uri.path());
    let sent = Presented {
        token: bearer(header_of(header::AUTHORIZATION.as_str())).unwrap_or_default(),
        method: request.method.as_str(),
        url: &url,
        pod_token: header_of(POD_TOKEN_HEADER),
        proof: header_of(PROOF_HEADER),
    };
    let checked = app.sender.check(&grant.cnf, sent).await;
    let named = |text: &str| Some(text.to_owned()).filter(|text| !text.is_empty());
    record["agent_id"] = json!(named(&grant.agent_id));
    record["bound_to"] = json!(grant.cnf.get("kind"));
    record["identity"] = json!(checked.as_ref().ok());
    record["method"] = json!(request.method.as_str());
    record["outcome"] = json!(checked.as_ref().map_or_else(|error| format!("identity: {error}"), |_| "ok".into()));
    record["run_id"] = json!(named(&grant.run_id));
    tracing::info!("{label} {record}");
    match checked {
        Ok(_) => Ok(()),
        Err(_) => Err(ApiError::status(StatusCode::FORBIDDEN, "Not authorized to access this service")),
    }
}

async fn serve(app: Arc<Services>, request: Request) -> Result<Admitted, ApiError> {
    let (proof, grant) = authenticate(&app, &request)?;
    let (head, body) = request.into_parts();
    if let Some(grant) = &grant {
        let record = json!({ "sources": grant.grants.keys().collect::<Vec<_>>() });
        check_sender(&app, "datasource_audit", &grant.envelope, record, &head).await?;
    }
    let request = Request::from_parts(head, body);
    let server = McpServer {
        name: "datasources",
        instructions: "Query configured data sources. Each tool wraps one operation of one data source; upstream \
                       dependencies are resolved automatically.",
        hosts: app.settings.agent_mcp_allowed_hosts(),
    };
    let tools = Arc::new(Granted { tools: app.source_tools.clone(), grant });
    Ok(proof.admit(server.answer(tools, request).await))
}

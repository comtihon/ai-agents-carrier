//! `/mcp/proxy` and `/llm-proxy`: agents reach credentialed services through
//! carrier, with a grant instead of the credential.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::request::Parts;
use axum::http::{header, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::Response;
use axum::RequestExt;
use carrier_auth::identity::{POD_TOKEN_HEADER, PROOF_HEADER};
use carrier_core::{json, Error, Value};
use carrier_integrations::mcp::broker::{
    Forwarded, GitCredentials, LlmProxy, LlmRequest, McpBroker, McpSession, Sender,
};
use carrier_integrations::mcp::respond;

use super::{authorization, open, url_of, AgentApi};
use crate::app::Services;
use crate::http::{header_text, read_body, Admitted, ApiError, Evidence, Param, Proof, Routes};

/// Made only for a sender whose grant was checked.
impl Evidence for McpSession {}
impl Evidence for GitCredentials {}
impl Evidence for Forwarded {}

/// What the largest provider accepts.
const LLM_BODY_LIMIT: usize = 32 << 20;

pub fn routes(api: &Arc<AgentApi>) -> Routes {
    Routes::default()
        .open_mcp_below("/mcp/proxy", open(api, mcp))
        .open_with_limit(Method::GET, "/llm-proxy/{provider}/{*path}", LLM_BODY_LIMIT, open(api, llm))
        .open_with_limit(Method::POST, "/llm-proxy/{provider}/{*path}", LLM_BODY_LIMIT, open(api, llm))
}

impl AgentApi {
    /// Not found when the deployment does not broker.
    fn proxies(&self) -> Result<(&McpBroker, &LlmProxy), Error> {
        let broker = self.broker.as_ref().ok_or_else(|| Error::NotFound("Not Found".into()))?;
        let services = broker.services.as_ref().map(|(mcp, llm)| (mcp, llm));
        let missing = || Error::Unavailable("MCP_BROKER_ENABLED is on, but this carrier has no integrations".into());
        services.ok_or_else(missing)
    }
}

fn sender<'a>(parts: &'a Parts, url: &'a str) -> Sender<'a> {
    Sender {
        method: parts.method.as_str(),
        url,
        authorization: authorization(parts),
        api_key: header_text(&parts.headers, "x-api-key"),
        pod_token: header_text(&parts.headers, POD_TOKEN_HEADER),
        proof: header_text(&parts.headers, PROOF_HEADER),
    }
}

/// `/mcp/proxy/<server>`, or `/mcp/proxy/<server>/git-credentials`.
async fn mcp(_: Arc<Services>, api: Arc<AgentApi>, mut request: Request) -> Result<Admitted, ApiError> {
    let (broker, _) = api.proxies()?;
    let Param(rest) = request.extract_parts::<Param<String>>().await?;
    let rest = rest.trim_end_matches('/');
    let not_allowed = || ApiError::status(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
    let git = rest.strip_suffix("/git-credentials");
    if git.is_some() && request.method() != Method::POST {
        return Err(not_allowed());
    }
    let (parts, body) = request.into_parts();
    let url = url_of(&parts);
    let sender = sender(&parts, &url);
    if let Some(server) = git {
        let credentials = broker.git_credentials(server, &sender).await?;
        let proof = Proof::of(&credentials);
        let headers = [(header::CONTENT_TYPE, GitCredentials::CONTENT_TYPE), (header::CACHE_CONTROL, "no-store")];
        return Ok(proof.admit((headers, credentials.0)));
    }
    let session = broker.admit(rest, &sender).await?;
    if parts.method != Method::POST {
        // No stream to listen on and no session to end.
        return Err(not_allowed());
    }
    let proof = Proof::of(&session);
    let content = read_body(Request::from_parts(parts.clone(), body)).await?;
    let Ok(message) = serde_json::from_slice::<Value>(&content) else {
        let fault = json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "Parse error" } });
        return Ok(proof.admit((StatusCode::BAD_REQUEST, axum::Json(fault))));
    };
    Ok(match respond(&session, &message).await {
        Some(reply) => proof.admit(axum::Json(reply)),
        None => proof.admit(StatusCode::ACCEPTED),
    })
}

/// A refusal as the SDKs of the providers read it.
fn refusal(status: u16, body: Value) -> Admitted {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    Proof::public("a refusal gives nothing away").admit((status, axum::Json(body)))
}

fn relay(forwarded: Forwarded) -> Response {
    let mut response = Response::new(Body::from_stream(forwarded.body.bytes_stream()));
    *response.status_mut() = StatusCode::from_u16(forwarded.status).unwrap_or(StatusCode::BAD_GATEWAY);
    for (name, value) in forwarded.headers {
        if let (Ok(name), Ok(value)) = (HeaderName::try_from(name), HeaderValue::from_bytes(&value)) {
            response.headers_mut().append(name, value);
        }
    }
    response
}

async fn llm(_: Arc<Services>, api: Arc<AgentApi>, mut request: Request) -> Result<Admitted, ApiError> {
    let (_, proxy) = api.proxies()?;
    let Param((provider, path)) = request.extract_parts::<Param<(String, String)>>().await?;
    let (parts, body) = request.into_parts();
    let content = read_body(Request::from_parts(parts.clone(), body)).await?;
    let url = url_of(&parts);
    let headers = parts.headers.iter();
    let headers = headers.filter_map(|(name, value)| Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned())));
    let forwarded = proxy
        .forward(LlmRequest {
            provider: &provider,
            path: &path,
            query: parts.uri.query().unwrap_or_default(),
            sender: sender(&parts, &url),
            headers: headers.collect(),
            body: content.to_vec(),
        })
        .await;
    Ok(match forwarded {
        Ok(forwarded) => Proof::of(&forwarded).admit(relay(forwarded)),
        Err(refused) => refusal(refused.status, refused.body()),
    })
}

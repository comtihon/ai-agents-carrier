//! `/mcp/proxy` and `/llm-proxy`: agents reach credentialed services through
//! carrier, with a grant instead of the credential.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::multipart::{Multipart, MultipartError};
use axum::extract::{DefaultBodyLimit, FromRequest, Request};
use axum::http::request::Parts;
use axum::http::{header, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::Response;
use axum::RequestExt;
use carrier_auth::identity::{POD_TOKEN_HEADER, PROOF_HEADER};
use carrier_core::{json, Error, Value};
use carrier_integrations::mcp::broker::{
    Forwarded, GitCredentials, LlmProxy, LlmRequest, McpBroker, McpSession, Sender, Upload, UPLOAD_LIMIT, UPLOAD_PATH,
    UPLOAD_WINDOW,
};
use carrier_integrations::mcp::respond;

use super::{authorization, open, url_of, AgentApi};
use crate::app::Services;
use crate::http::{header_text, read_body, Admitted, ApiError, Evidence, Param, Proof, Routes};

/// Made only for a sender whose grant was checked.
impl Evidence for McpSession {}
impl Evidence for GitCredentials {}
impl Evidence for Upload {}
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

/// `/mcp/proxy/<server>/uploads/<id>`: files `upload_files` announced.
async fn upload(broker: &McpBroker, server: &str, id: &str, request: Request) -> Result<Admitted, ApiError> {
    let authorization = header_text(request.headers(), header::AUTHORIZATION.as_str());
    let upload = broker.upload(server, id, authorization).await?;
    let proof = Proof::of(&upload);
    let late = |_| Err(ApiError::status(StatusCode::REQUEST_TIMEOUT, "The files did not arrive in time"));
    match tokio::time::timeout(UPLOAD_WINDOW, form_files(request)).await.unwrap_or_else(late) {
        Ok(files) => Ok(proof.admit(axum::Json(upload.commit(files).await?))),
        Err(error) => {
            upload.abandon("the files could not be read");
            Err(error)
        }
    }
}

/// The parts of a form by name. Without a form there are none.
async fn form_files(mut request: Request) -> Result<BTreeMap<String, Vec<u8>>, ApiError> {
    let mut files = BTreeMap::new();
    if !request.headers().contains_key(header::CONTENT_TYPE) {
        return Ok(files);
    }
    let unreadable = |error: MultipartError| match error.status() {
        StatusCode::PAYLOAD_TOO_LARGE => {
            let most = format!("The files are larger than {} MiB together; nothing was committed", UPLOAD_LIMIT >> 20);
            ApiError::status(StatusCode::PAYLOAD_TOO_LARGE, most)
        }
        status => ApiError::status(status, error.body_text()),
    };
    DefaultBodyLimit::max(UPLOAD_LIMIT).apply(&mut request);
    let form = Multipart::from_request(request, &()).await;
    let mut form = form.map_err(|error| ApiError::status(error.status(), error.body_text()))?;
    while let Some(part) = form.next_field().await.map_err(unreadable)? {
        let name = part.name().unwrap_or_default().to_owned();
        let content = part.bytes().await.map_err(unreadable)?;
        if files.insert(name, content.to_vec()).is_some() {
            return Err(Error::Invalid("the upload has two files of one name".into()).into());
        }
    }
    Ok(files)
}

/// `/mcp/proxy/<server>`, `/mcp/proxy/<server>/git-credentials`, or
/// `/mcp/proxy/<server>/uploads/<id>`.
async fn mcp(_: Arc<Services>, api: Arc<AgentApi>, mut request: Request) -> Result<Admitted, ApiError> {
    let (broker, _) = api.proxies()?;
    let Param(rest) = request.extract_parts::<Param<String>>().await?;
    let rest = rest.trim_end_matches('/');
    let not_allowed = || ApiError::status(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
    let git = rest.strip_suffix("/git-credentials");
    let uploaded = rest.split_once(UPLOAD_PATH);
    if (git.is_some() || uploaded.is_some()) && request.method() != Method::POST {
        return Err(not_allowed());
    }
    if let Some((server, id)) = uploaded {
        return upload(broker, server, id, request).await;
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

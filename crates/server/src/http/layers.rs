use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{ConnectInfo, MatchedPath, Request, State};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin, CorsLayer};
use tracing::Instrument;
use uuid::Uuid;

use super::error::ApiError;
use crate::app::{reporting, Services};

const REQUEST_ID: &str = "x-request-id";

/// A header as text.
pub(crate) fn text<'h>(headers: &'h HeaderMap, name: &str) -> Option<&'h str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Attach the caller. Runs before routing decides anything, so a path that
/// does not exist needs a token as well.
pub(super) async fn authenticate(State(app): State<Arc<Services>>, mut request: Request, next: Next) -> Response {
    let authorization = text(request.headers(), header::AUTHORIZATION.as_str()).map(str::to_owned);
    let (method, path) = (request.method().as_str().to_owned(), request.uri().path().to_owned());
    match app.authenticator.request(&method, &path, authorization.as_deref()).await {
        Ok(Some(caller)) => {
            request.extensions_mut().insert(caller);
        }
        Ok(None) => {}
        Err(error) => return ApiError::from(error).into_response(),
    }
    next.run(request).await
}

/// Kept when the client sent a harmless one, so that logs can be joined.
fn request_id(headers: &HeaderMap) -> String {
    let harmless = |id: &&str| {
        (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    };
    text(headers, REQUEST_ID).filter(harmless).map_or_else(|| Uuid::new_v4().to_string(), str::to_owned)
}

/// One log line per request, with the route pattern: real paths and queries
/// carry single-use tokens.
pub(super) async fn log(request: Request, next: Next) -> Response {
    let id = request_id(request.headers());
    let method = request.method().clone();
    let route = request.extensions().get::<MatchedPath>().map_or("(no route)", MatchedPath::as_str).to_owned();
    let span = tracing::info_span!("request", %id);
    let begun = Instant::now();
    let mut response = next.run(request).instrument(span.clone()).await;
    let (status, ms) = (response.status().as_u16(), begun.elapsed().as_millis());
    reporting::request(method.as_str(), &route, status, begun.elapsed());
    span.in_scope(|| {
        if status >= 500 {
            tracing::warn!(%method, route, status, ms, "answered");
        } else if route.starts_with("/health") || route == "/ready" {
            tracing::debug!(%method, route, status, ms, "answered");
        } else {
            tracing::info!(%method, route, status, ms, "answered");
        }
    });
    if let Ok(value) = HeaderValue::from_str(&id) {
        response.headers_mut().insert(REQUEST_ID, value);
    }
    response
}

/// Tell the takeover that users reach this process. Probes and requests from
/// the same machine say nothing about that.
pub(super) async fn notice_traffic(State(app): State<Arc<Services>>, request: Request, next: Next) -> Response {
    if let Some(takeover) = &app.takeover {
        let path = request.uri().path().trim_end_matches('/');
        let below = |probe: &str| path.strip_prefix(probe).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
        let probe =
            app.settings.instance_takeover.probe_paths.iter().any(|p| !p.is_empty() && below(p.trim_end_matches('/')));
        let peer = request.extensions().get::<ConnectInfo<SocketAddr>>();
        if !probe && !peer.is_some_and(|peer| peer.0.ip().to_canonical().is_loopback()) {
            takeover.saw_traffic();
        }
    }
    next.run(request).await
}

/// The origins the deployment lists, with credentials. `*` admits any origin:
/// it is echoed, because browsers refuse the literal together with credentials.
pub(super) fn cors(origins: &[String]) -> CorsLayer {
    let layer = CorsLayer::new()
        .allow_methods(AllowMethods::mirror_request())
        .allow_headers(AllowHeaders::mirror_request())
        .allow_credentials(true)
        .max_age(std::time::Duration::from_secs(600));
    if origins.iter().any(|origin| origin == "*") {
        return layer.allow_origin(AllowOrigin::mirror_request());
    }
    layer.allow_origin(AllowOrigin::list(origins.iter().filter_map(|origin| HeaderValue::from_str(origin).ok())))
}

use axum::body::{to_bytes, Body, HttpBody};
use axum::extract::Request;
use axum::http::{header, HeaderMap, Method};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use carrier_core::Error;
use carrier_net::mask::masker;
use futures::StreamExt;

use super::error::ApiError;

fn is_text(headers: &HeaderMap) -> bool {
    let value = |name| headers.get(name).and_then(|v: &axum::http::HeaderValue| v.to_str().ok()).unwrap_or_default();
    let encoding = value(header::CONTENT_ENCODING);
    if !encoding.is_empty() && encoding != "identity" {
        return false;
    }
    let kind = value(header::CONTENT_TYPE).split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    let names = ["json", "xml", "yaml", "javascript", "x-ndjson", "csv", "x-www-form-urlencoded"];
    kind.starts_with("text/") || names.iter().any(|name| kind.contains(name))
}

/// Remove secrets carrier holds from what it answers: a step or an upstream
/// may have put one into its output.
///
/// A body whose length is known is masked whole. In a stream a secret split
/// between two chunks passes.
pub(super) async fn mask_response(request: Request, next: Next) -> Response {
    let head = request.method() == Method::HEAD;
    let response = next.run(request).await;
    if head || !is_text(response.headers()) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    if body.size_hint().exact().is_some() {
        let bytes = match to_bytes(body, usize::MAX).await {
            Ok(bytes) => bytes,
            Err(error) => return ApiError::from(Error::internal(error)).into_response(),
        };
        let bytes = masker().mask_bytes(&bytes, false).map_or(bytes, Into::into);
        parts.headers.remove(header::CONTENT_LENGTH);
        return Response::from_parts(parts, Body::from(bytes));
    }
    let promised = parts.headers.contains_key(header::CONTENT_LENGTH);
    let chunks = body
        .into_data_stream()
        .map(move |chunk| chunk.map(|bytes| masker().mask_bytes(&bytes, promised).map_or(bytes, Into::into)));
    Response::from_parts(parts, Body::from_stream(chunks))
}

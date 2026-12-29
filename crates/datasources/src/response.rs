//! Reading an API's answer.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use futures::StreamExt;

use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::mask::{mask_text, mask_value};

use crate::model::{DataSourceDefinition, OperationDefinition};
use crate::text::{sha256_hex, type_name};
use crate::traffic::Traffic;

/// Largest binary body; it becomes one base64 field of one record.
pub(crate) const BINARY_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// Marks the record a binary response became.
const BINARY_MARKER: &str = "__binary__";

/// Why one request failed. The status decides about a retry and whether a walk
/// over pages has simply come to its end.
#[derive(Debug)]
pub(crate) struct RequestError {
    pub status: Option<u16>,
    pub error: Error,
}

impl From<Error> for RequestError {
    fn from(error: Error) -> Self {
        Self { status: None, error }
    }
}

impl RequestError {
    /// Whether the same request may succeed a moment later. A refusal of the
    /// request itself (400, 404, a blocked host) stays one.
    pub fn is_transient(&self) -> bool {
        match self.status {
            Some(status) => status >= 500 || matches!(status, 408 | 425 | 429),
            None => matches!(self.error, Error::Unavailable(_) | Error::Upstream(_)),
        }
    }
}

fn media_type(response: &reqwest::Response) -> String {
    let header = response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
    header.unwrap_or_default().split(';').next().unwrap_or_default().trim().to_lowercase()
}

/// APIs label JSON loosely (`text/plain`, no type at all), so everything that
/// is some kind of text is parsed as JSON.
fn is_binary(media_type: &str) -> bool {
    let textual = media_type.is_empty()
        || media_type.starts_with("text/")
        || media_type.ends_with("+json")
        || media_type.ends_with("+xml")
        || matches!(
            media_type,
            "application/json"
                | "application/javascript"
                | "application/x-javascript"
                | "application/xml"
                | "application/x-ndjson"
        );
    !textual
}

/// `Client error '404 Not Found' for url '…'`, with secret arguments removed.
pub(crate) fn status_error(response: &reqwest::Response) -> Option<RequestError> {
    let status = response.status();
    if status.is_success() {
        return None;
    }
    let kind = match status.as_u16() {
        400..=499 => "Client error",
        500..=599 => "Server error",
        300..=399 => "Redirect response",
        _ => "Unexpected response",
    };
    let text = mask_text(&format!("{kind} '{status}' for url '{}'", response.url()));
    Some(RequestError { status: Some(status.as_u16()), error: Error::Upstream(text) })
}

/// The answer as JSON, with credentials it happens to carry masked: run state
/// is readable by everyone who sees the run. An empty body is null.
pub(crate) async fn read(
    response: reqwest::Response,
    source: &DataSourceDefinition,
    op: &OperationDefinition,
    traffic: &Traffic,
) -> Result<Value, RequestError> {
    if let Some(error) = status_error(&response) {
        return Err(error);
    }
    let media_type = media_type(&response);
    if is_binary(&media_type) {
        return Ok(binary(response, &media_type, source, op, traffic).await?);
    }
    let body = response.bytes().await.map_err(|_| {
        Error::Unavailable(format!("data source '{}' operation '{}': the response broke off", source.id, op.name))
    })?;
    traffic.received(body.len());
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    let parsed: Value = serde_json::from_slice(&body).map_err(|error| {
        let label = if media_type.is_empty() { "no content type" } else { &media_type };
        Error::Upstream(format!(
            "data source '{}' operation '{}': the response is not JSON ({label}): {error}",
            source.id, op.name
        ))
    })?;
    Ok(mask_value(parsed))
}

/// Image, PDF, archive: one record. The base64 text is not masked, a chance
/// match would corrupt the file.
async fn binary(
    response: reqwest::Response,
    media_type: &str,
    source: &DataSourceDefinition,
    op: &OperationDefinition,
    traffic: &Traffic,
) -> Result<Value> {
    // base64 grows the body by a third.
    let cap = source.byte_limit().map_or(BINARY_MAX_BYTES, |max| BINARY_MAX_BYTES.min(max / 4 * 3));
    let announced = response.content_length();
    let too_large = |size: u64, known: bool| {
        let size = if known { size.to_string() } else { format!("more than {size}") };
        Error::Invalid(format!(
            "data source '{}' operation '{}': binary response of {size} bytes is over the {cap}-byte limit",
            source.id, op.name
        ))
    };
    if let Some(size) = announced.filter(|size| *size > cap) {
        return Err(too_large(size, true));
    }
    let mut data = Vec::new();
    let mut body = response.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|_| {
            Error::Unavailable(format!("data source '{}' operation '{}': the response broke off", source.id, op.name))
        })?;
        traffic.received(chunk.len());
        data.extend_from_slice(&chunk);
        if data.len() as u64 > cap {
            return Err(too_large(cap, false));
        }
    }
    Ok(json!({
        BINARY_MARKER: true,
        "content_type": media_type,
        "bytes": data.len(),
        "sha256": sha256_hex(&data),
        "data_base64": STANDARD.encode(&data),
    }))
}

/// Content type and base64 data of a record a binary response became.
pub fn binary_record(value: &Value) -> Option<(&str, &str)> {
    let marked = value.get(BINARY_MARKER)? == &Value::Bool(true);
    let data = value.get("data_base64")?.as_str()?;
    marked.then(|| (value.get("content_type").and_then(Value::as_str).unwrap_or_default(), data))
}

fn has_type(value: &Value, expected: &str) -> bool {
    match expected {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    }
}

/// Check the top-level type, required keys and property types of a response.
pub(crate) fn check_schema(op: &OperationDefinition, data: &Value, schema: &Object) -> Result<()> {
    let refuse = |what: String| Err(Error::Upstream(format!("Operation '{}' response {what}", op.name)));
    if let Some(expected) = schema.get("type").and_then(Value::as_str).filter(|t| !has_type(data, t)) {
        return refuse(format!("is {}, expected {expected}", type_name(data)));
    }
    let Value::Object(data) = data else { return Ok(()) };
    for key in schema.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        if !data.contains_key(key) {
            return refuse(format!("is missing required key '{key}'"));
        }
    }
    for (key, spec) in schema.get("properties").and_then(Value::as_object).into_iter().flatten() {
        let (Some(value), Some(expected)) = (data.get(key), spec.get("type").and_then(Value::as_str)) else { continue };
        if !value.is_null() && !has_type(value, expected) {
            return refuse(format!("key '{key}' is {}, expected {expected}", type_name(value)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_the_declared_shape() {
        let op = OperationDefinition::new("get", "GET");
        let schema = json!({
            "type": "object", "required": ["id"], "properties": {"id": {"type": "integer"}, "tags": {"type": "array"}},
        });
        let check = |data: Value| check_schema(&op, &data, schema.as_object().unwrap()).map_err(|e| e.to_string());
        assert_eq!(check(json!({"id": 1, "tags": null})), Ok(()));
        assert_eq!(check(json!([])).unwrap_err(), "Operation 'get' response is list, expected object");
        assert_eq!(check(json!({})).unwrap_err(), "Operation 'get' response is missing required key 'id'");
        assert_eq!(
            check(json!({"id": 1.5})).unwrap_err(),
            "Operation 'get' response key 'id' is float, expected integer"
        );
        assert_eq!(
            check(json!({"id": 1, "tags": "a"})).unwrap_err(),
            "Operation 'get' response key 'tags' is str, expected array"
        );
    }

    #[test]
    fn tells_binary_from_loosely_labelled_json() {
        for (media_type, expected) in [
            ("", false),
            ("text/plain", false),
            ("application/json", false),
            ("application/graphql-response+json", false),
            ("image/png", true),
            ("application/pdf", true),
            ("application/octet-stream", true),
        ] {
            assert_eq!(is_binary(media_type), expected, "{media_type}");
        }
    }
}

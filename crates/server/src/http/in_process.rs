//! The API called from within the process.
//!
//! Tools of the management server and of the chat agent do what a route does
//! by calling that route as the caller they serve: with the same checks, and
//! without the request leaving the process.

use axum::body::{to_bytes, Body};
use axum::extract::Request;
use axum::http::{header, Method, StatusCode};
use axum::response::IntoResponse;
use axum::Router;
use carrier_core::model::Caller;
use carrier_core::{Error, Value};
use tower::ServiceExt;

/// Every route without the layers that belong to a connection:
/// authentication, CORS, logging. In the extensions of every request.
#[derive(Clone)]
pub struct InProcess(Router);

/// An answer that was not a success.
#[derive(Debug, Clone, PartialEq)]
pub struct Refused {
    pub status: StatusCode,
    pub detail: Value,
}

impl Refused {
    /// The reason as one text; a list of violations is joined.
    pub fn text(&self) -> String {
        match &self.detail {
            Value::String(text) => text.clone(),
            Value::Array(violations) => {
                let line = |violation: &Value| {
                    let place = violation["loc"].as_array().into_iter().flatten().skip(1);
                    let place: Vec<_> =
                        place.map(|p| p.as_str().map_or_else(|| p.to_string(), str::to_owned)).collect();
                    let message = violation["msg"].as_str().unwrap_or_default();
                    if place.is_empty() {
                        message.to_owned()
                    } else {
                        format!("{}: {message}", place.join("."))
                    }
                };
                violations.iter().map(line).collect::<Vec<_>>().join("; ")
            }
            other => other.to_string(),
        }
    }

    /// Whether no route exists for the request, as opposed to a route that did
    /// not find its item: the part of carrier that has it is not there.
    pub fn is_no_route(&self) -> bool {
        self.status == StatusCode::NOT_FOUND && self.detail == "Not Found"
    }
}

impl InProcess {
    pub(super) fn new(routes: Router) -> Self {
        Self(routes)
    }

    /// The JSON answer of a route to `caller`; `null` when it has none.
    pub async fn call(
        &self,
        caller: &Caller,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, Refused> {
        let failed =
            |error: Error| Refused { status: StatusCode::INTERNAL_SERVER_ERROR, detail: error.to_string().into() };
        let content = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
        let request = Request::builder().method(method).uri(path).header(header::CONTENT_TYPE, "application/json");
        let mut request = request.body(content).map_err(|error| failed(Error::internal(error)))?;
        request.extensions_mut().insert(caller.clone());
        let response = match self.0.clone().oneshot(request).await {
            Ok(response) => response.into_response(),
            Err(never) => match never {},
        };
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.map_err(|error| failed(Error::internal(error)))?;
        let mut answer: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).map_err(|error| failed(Error::internal(error)))?
        };
        if status.is_success() {
            return Ok(answer);
        }
        Err(Refused { status, detail: answer.get_mut("detail").map(Value::take).unwrap_or(answer) })
    }
}

/// `text` as one segment of a path or one value of a query.
pub fn segment(text: &str) -> String {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-_.~".contains(&b);
    // A path of dots would be another path.
    let dots = text.bytes().all(|b| b == b'.');
    text.bytes().map(|b| if plain(b) && !dots { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}

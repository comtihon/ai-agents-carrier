use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use carrier_core::{json, Error, Object, Value};

pub type ApiResult<T = axum::Json<Value>> = Result<T, ApiError>;

/// One invalid part of a request, as `detail` lists them.
#[derive(Debug, Clone, PartialEq)]
pub struct Violation {
    /// Machine-readable, e.g. `missing`.
    pub kind: &'static str,
    /// Where: `["body", "name"]`.
    pub loc: Vec<Value>,
    pub msg: String,
    pub input: Value,
}

/// A refused request. Every body is `{"detail": …}`: a text, or a list of
/// [`Violation`]s, or the reply of a failed trial.
#[derive(Debug, Clone, PartialEq)]
pub enum ApiError {
    Refused(Error),
    Violations(Vec<Violation>),
    Detail(StatusCode, Value),
}

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        Self::Refused(error)
    }
}

impl From<Violation> for ApiError {
    fn from(violation: Violation) -> Self {
        Self::Violations(vec![violation])
    }
}

impl ApiError {
    /// A status [`Error`] has no variant for.
    pub fn status(status: StatusCode, detail: impl Into<String>) -> Self {
        Self::Detail(status, Value::String(detail.into()))
    }
}

pub fn status_of(error: &Error) -> StatusCode {
    match error {
        Error::BadRequest(_) => StatusCode::BAD_REQUEST,
        Error::Unauthorized(_) => StatusCode::UNAUTHORIZED,
        Error::Forbidden(_) => StatusCode::FORBIDDEN,
        Error::NotFound(_) => StatusCode::NOT_FOUND,
        Error::Conflict(_) => StatusCode::CONFLICT,
        Error::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
        Error::Exhausted(_) => StatusCode::TOO_MANY_REQUESTS,
        Error::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        Error::Upstream(_) => StatusCode::BAD_GATEWAY,
        Error::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

impl From<Violation> for Value {
    fn from(violation: Violation) -> Self {
        let mut entry = Object::new();
        entry.insert("type".into(), violation.kind.into());
        entry.insert("loc".into(), Value::Array(violation.loc));
        entry.insert("msg".into(), violation.msg.into());
        entry.insert("input".into(), violation.input);
        Value::Object(entry)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, detail) = match self {
            Self::Refused(error) => {
                let status = status_of(&error);
                let text = if let Error::Internal(cause) = &error {
                    tracing::error!(%cause, "a request failed");
                    "Internal Server Error".to_owned()
                } else {
                    error.to_string()
                };
                (status, Value::String(text))
            }
            Self::Violations(all) => (StatusCode::UNPROCESSABLE_ENTITY, all.into_iter().map(Value::from).collect()),
            Self::Detail(status, detail) => (status, detail),
        };
        (status, axum::Json(json!({ "detail": detail }))).into_response()
    }
}

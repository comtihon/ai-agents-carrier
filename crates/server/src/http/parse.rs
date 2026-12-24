use std::fmt::Display;

use axum::body::Bytes;
use axum::extract::{FromRequest, FromRequestParts, Path, Request};
use axum::http::request::Parts;
use axum::http::{header, StatusCode};
use carrier_core::{json, Error, Value};
use serde::de::DeserializeOwned;

use super::error::{ApiError, Violation};
use super::violations;

/// A JSON body. An invalid one is refused with the paths of the bad fields.
pub struct Json<T>(pub T);

/// `application/json` and its `+json` relatives. A request without a content
/// type counts as JSON.
fn is_json(parts: &axum::http::HeaderMap) -> bool {
    let Some(kind) = parts.get(header::CONTENT_TYPE) else { return true };
    let kind = kind.to_str().unwrap_or_default().split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    kind == "application/json" || (kind.starts_with("application/") && kind.ends_with("+json"))
}

/// Deserialize `body` or say which fields are wrong.
pub(super) fn typed<T: DeserializeOwned>(body: Value) -> Result<T, ApiError> {
    violations::typed(&body).map_err(ApiError::Violations)
}

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Json<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, ApiError> {
        let as_json = is_json(request.headers());
        let bytes = body(request, state).await?;
        let whole = |kind, msg: String| Violation { kind, loc: vec!["body".into()], msg, input: Value::Null };
        if bytes.is_empty() {
            return Err(whole("missing", "Field required".into()).into());
        }
        if !as_json {
            let msg = "Input should be a valid dictionary or object to extract fields from";
            return Err(whole("model_attributes_type", msg.into()).into());
        }
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|e| whole("json_invalid", format!("JSON decode error: {e}")))?;
        Ok(Self(typed(value)?))
    }
}

/// An optional body: absent and `null` are `None`.
impl<S: Send + Sync, T: DeserializeOwned> axum::extract::OptionalFromRequest<S> for Json<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Option<Self>, ApiError> {
        let bytes = body(request, state).await?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let loc = vec!["body".into()];
        let value: Value = serde_json::from_slice(&bytes).map_err(|e| Violation {
            kind: "json_invalid",
            loc,
            msg: format!("JSON decode error: {e}"),
            input: Value::Null,
        })?;
        Ok(typed::<Option<T>>(value)?.map(Self))
    }
}

/// The whole body, within the limit of its route.
pub(super) async fn body<S: Send + Sync>(request: Request, state: &S) -> Result<Bytes, ApiError> {
    Bytes::from_request(request, state).await.map_err(|rejection| {
        let status = rejection.status();
        let text = if status == StatusCode::PAYLOAD_TOO_LARGE {
            "The request body is too large".to_owned()
        } else {
            rejection.body_text()
        };
        ApiError::status(status, text)
    })
}

/// The body of a request whose handler checks it before parsing it.
pub(crate) async fn read_body(request: Request) -> Result<Bytes, ApiError> {
    body(request, &()).await
}

/// Path parameters, by position.
pub struct Param<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned + Send> FromRequestParts<S> for Param<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let Path(value) = Path::<T>::from_request_parts(parts, state)
            .await
            .map_err(|rejection| ApiError::Refused(Error::BadRequest(rejection.body_text())))?;
        Ok(Self(value))
    }
}

/// The query string.
pub struct Params(Vec<(String, String)>);

impl<S: Send + Sync> FromRequestParts<S> for Params {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApiError> {
        let query = parts.uri.query().unwrap_or_default();
        Ok(Self(url::form_urlencoded::parse(query.as_bytes()).into_owned().collect()))
    }
}

/// Text a query parameter accepts, with its meaning.
pub type Choice<T> = (&'static str, T);

fn invalid(name: &str, kind: &'static str, msg: impl Display, input: &str) -> ApiError {
    let loc = vec!["query".into(), name.into()];
    Violation { kind, loc, msg: msg.to_string(), input: json!(input) }.into()
}

impl Params {
    /// The last value of `name`.
    pub fn text(&self, name: &str) -> Option<&str> {
        self.0.iter().rev().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    pub fn repeated(&self, name: &str) -> Vec<String> {
        self.0.iter().filter(|(key, _)| key == name).map(|(_, value)| value.clone()).collect()
    }

    pub fn required(&self, name: &str) -> Result<&str, ApiError> {
        self.text(name).ok_or_else(|| {
            let loc = vec!["query".into(), name.into()];
            Violation { kind: "missing", loc, msg: "Field required".into(), input: Value::Null }.into()
        })
    }

    /// A whole number within `range`, else `default` when absent.
    pub fn number(&self, name: &str, default: u64, range: std::ops::RangeInclusive<u64>) -> Result<u64, ApiError> {
        let Some(text) = self.text(name) else { return Ok(default) };
        let number: i64 = text.trim().parse().map_err(|_| {
            invalid(name, "int_parsing", "Input should be a valid integer, unable to parse string as an integer", text)
        })?;
        match u64::try_from(number) {
            Ok(number) if range.contains(&number) => Ok(number),
            Ok(number) if number > *range.end() => Err(invalid(
                name,
                "less_than_equal",
                format!("Input should be less than or equal to {}", range.end()),
                text,
            )),
            _ => {
                let msg = format!("Input should be greater than or equal to {}", range.start());
                Err(invalid(name, "greater_than_equal", msg, text))
            }
        }
    }

    pub fn flag(&self, name: &str) -> Result<Option<bool>, ApiError> {
        let Some(text) = self.text(name) else { return Ok(None) };
        match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" | "t" | "y" => Ok(Some(true)),
            "0" | "false" | "no" | "off" | "f" | "n" => Ok(Some(false)),
            _ => {
                let msg = "Input should be a valid boolean, unable to interpret input";
                Err(invalid(name, "bool_parsing", msg, text))
            }
        }
    }

    pub fn choice<T: Copy>(&self, name: &str, choices: &[Choice<T>]) -> Result<Option<T>, ApiError> {
        let Some(text) = self.text(name) else { return Ok(None) };
        if let Some((_, value)) = choices.iter().find(|(accepted, _)| *accepted == text) {
            return Ok(Some(*value));
        }
        let names: Vec<_> = choices.iter().map(|(name, _)| format!("'{name}'")).collect();
        let expected = match names.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
            _ => names.concat(),
        };
        Err(invalid(name, "literal_error", format!("Input should be {expected}"), text))
    }
}

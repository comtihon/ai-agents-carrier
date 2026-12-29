//! The API of the integrations. Webhooks check the signature of the raw body
//! before they read anything in it.

mod brain;
mod callbacks;
mod dependents;
mod events;
mod gbrain;
mod github;
mod repos;
mod sentry;
mod slack;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, Request};
use axum::http::{HeaderMap, Method, StatusCode};
use carrier_agents::setup::access::github_presets;
use carrier_core::model::Caller;
use carrier_core::{Error, Value};
use carrier_integrations::mcp::access_catalogue;

use super::Parts;
use crate::app::Services;
use crate::http::{header_text, read_body, ApiError, ApiResult, Evidence, Proof, Routes};
use crate::routes::answer;

/// `api`: the prefix of the REST API.
pub(super) fn all(api: &str) -> Routes {
    let versioned = [
        callbacks::routes(),
        dependents::routes(),
        events::routes(),
        gbrain::routes(),
        github::routes(),
        repos::routes(),
        sentry::routes(),
        slack::routes(),
        Routes::default().get("/integrations/mcp/access-presets", access_presets),
    ];
    versioned.into_iter().fold(Routes::default(), Routes::merge).under(api).merge(brain::routes())
}

type Integrations = Extension<Arc<Parts>>;

/// The access levels agents can be given on the MCP servers.
async fn access_presets(Extension(parts): Integrations) -> ApiResult {
    answer(access_catalogue(&parts.mcp, github_presets, Some(&parts.github)).await)
}

/// Settings of the whole organisation. Who changes them; `None` with
/// authentication off.
fn super_admin(caller: &Caller) -> Result<Option<String>, Error> {
    match caller {
        Caller::System => Ok(None),
        Caller::User { subject, .. } if subject.is_super_admin => {
            let known = subject.email.as_ref().or(subject.name.as_ref()).unwrap_or(&subject.id);
            Ok(Some(known.clone()))
        }
        _ => Err(Error::Forbidden("Integration settings need super admin".into())),
    }
}

/// An integration was configured: create its default workflows where they
/// never were.
async fn seed(app: &Services) {
    if !app.integrations.seed().await.is_empty() {
        app.scheduler.workflows_changed();
    }
}

/// A webhook as it arrived.
struct Delivery {
    parts: Arc<Parts>,
    headers: HeaderMap,
    body: Bytes,
}

impl Delivery {
    async fn read(request: Request) -> Result<Self, ApiError> {
        let parts = parts_of(&request)?;
        let headers = request.headers().clone();
        Ok(Self { parts, headers, body: read_body(request).await? })
    }

    fn header(&self, name: &str) -> Option<&str> {
        header_text(&self.headers, name)
    }

    /// Only for a body whose signature was checked.
    fn json(&self, _: &Proof) -> Result<Value, ApiError> {
        serde_json::from_slice(&self.body).map_err(|_| ApiError::status(StatusCode::BAD_REQUEST, "body is not JSON"))
    }
}

/// Refuse to act on a `GET` that is not somebody opening a link. The router
/// answers `HEAD` with the handler of `GET`, and mail scanners and link previews
/// ask that; browsers load ahead what may be clicked.
fn opened_by_a_person(request: &Request) -> Result<(), ApiError> {
    if request.method() != Method::GET {
        return Err(ApiError::status(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed"));
    }
    let ahead = |name: &str| header_text(request.headers(), name).is_some_and(|value| value.contains("prefetch"));
    if ["sec-purpose", "purpose", "x-moz"].into_iter().any(ahead) {
        return Err(ApiError::status(StatusCode::BAD_REQUEST, "this link acts when it is opened, not before"));
    }
    Ok(())
}

fn parts_of(request: &Request) -> Result<Arc<Parts>, ApiError> {
    let parts = request.extensions().get::<Arc<Parts>>();
    Ok(Arc::clone(parts.ok_or_else(|| Error::internal("a route of the integrations was added without them"))?))
}

/// The integration a request claims to be from says it is.
struct Verified(());

impl Evidence for Verified {}

fn verified(valid: bool) -> Option<Proof> {
    valid.then(|| Proof::of(&Verified(())))
}

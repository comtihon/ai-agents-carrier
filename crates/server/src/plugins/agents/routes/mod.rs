//! The routes about agents at work: machines, pools, limits, callbacks and
//! the credential proxies.

mod callbacks;
mod concurrency;
mod enrollment;
mod files;
mod limits;
mod pools;
mod proxies;
mod runners;
mod sockets;
mod versions;

use std::future::Future;
use std::sync::Arc;

use axum::extract::Request;
use axum::http::header;
use carrier_agents::callbacks::AgentCallbacks;
use carrier_auth::identity::public_url;
use carrier_core::ports::{ChatAddon, Notifier, Suspension};
use carrier_core::{Error, Object, Value};
use serde::Serialize;

use super::{AgentApi, Runners};
use crate::app::Services;
use crate::http::{header_text, Admitted, ApiError, ApiResult, Routes};

/// The plugin's services, as handlers for users take them.
type Agents = axum::Extension<Arc<AgentApi>>;

pub(super) fn all(api: &Arc<AgentApi>, prefix: &str) -> Routes {
    let versioned = [
        callbacks::routes(api),
        concurrency::routes(),
        enrollment::routes(api),
        files::routes(),
        limits::routes(),
        pools::routes(),
        runners::routes(api),
        sockets::routes(api),
        versions::routes(),
    ];
    let versioned = versioned.into_iter().fold(Routes::default(), Routes::merge).under(prefix);
    versioned.merge(proxies::routes(api)).provide(Arc::clone(api))
}

pub(in crate::plugins) use enrollment::client_ip;

/// `handler` for a route that authenticates its requests itself.
fn open<F, R>(api: &Arc<AgentApi>, handler: F) -> impl Fn(Arc<Services>, Request) -> R + Clone + Send + Sync + 'static
where
    F: Fn(Arc<Services>, Arc<AgentApi>, Request) -> R + Clone + Send + Sync + 'static,
    R: Future<Output = Result<Admitted, ApiError>> + Send + 'static,
{
    let api = Arc::clone(api);
    move |app, request| handler(app, Arc::clone(&api), request)
}

impl AgentApi {
    fn runners(&self) -> Result<&Runners, Error> {
        self.runners.as_ref().ok_or_else(|| Error::NotFound("Runners are not enabled".into()))
    }
}

fn answer(value: impl Serialize) -> ApiResult {
    Ok(axum::Json(serde_json::to_value(value).map_err(Error::internal)?))
}

/// The URL the client addressed, which it signs in its proofs.
fn url_of(request: &axum::http::request::Parts) -> String {
    let header = |name: &str| header_text(&request.headers, name).map(str::to_owned);
    public_url(header, "http", request.uri.path())
}

pub(in crate::plugins) fn authorization(request: &axum::http::request::Parts) -> Option<&str> {
    header_text(&request.headers, header::AUTHORIZATION.as_str())
}

/// A body that must be a JSON document, whatever its content type says.
pub(in crate::plugins) async fn json_body(request: Request) -> Result<Value, ApiError> {
    let bytes = crate::http::read_body(request).await?;
    serde_json::from_slice(&bytes).map_err(|_| Error::BadRequest("JSON body required".into()).into())
}

/// Posts nothing: somebody other than a person answers.
struct Silent;

#[async_trait::async_trait]
impl Notifier for Silent {
    async fn questions(&self, _: Suspension<'_>, _: &ChatAddon, _: &[String]) -> Object {
        Object::new()
    }

    async fn decisions(&self, _: Suspension<'_>, _: &ChatAddon, _: &Object) -> Object {
        Object::new()
    }
}

/// `callbacks` that tell nobody.
fn silent(callbacks: &AgentCallbacks) -> AgentCallbacks {
    AgentCallbacks { notifier: Arc::new(Silent), ..callbacks.clone() }
}

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, FromRequestParts, Request, State};
use axum::handler::Handler;
use axum::http::request::Parts;
use axum::http::Method;
use axum::middleware::{from_fn, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, on, MethodFilter, MethodRouter};
use carrier_core::model::{Caller, Permission};
use carrier_core::{Error, Result};

use super::error::ApiError;
use super::proof::Admitted;
use crate::app::Services;

type AppState = Arc<Services>;

/// Largest request body, unless its route says otherwise.
const BODY_LIMIT: usize = 16 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteAuth {
    /// A caller with this permission.
    User(Permission),
    /// The handler authenticates the request, see [`super::Proof`].
    Open,
}

/// A route as declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteInfo {
    /// `MCP` for an endpoint that takes several methods, `WEBSOCKET` for one
    /// that upgrades a `GET`.
    pub method: String,
    pub path: String,
    pub auth: RouteAuth,
}

struct Route {
    info: RouteInfo,
    service: MethodRouter<AppState>,
}

type ServicesByPath = BTreeMap<String, MethodRouter<AppState>>;

/// Routes with who may use each. There is no way to add one without saying so.
#[derive(Default)]
pub struct Routes(Vec<Route>);

/// The authenticated caller. Missing, and the request refused, when a handler
/// that wants one is reached by a request nobody authenticated.
pub struct User(pub Caller);

impl<S: Send + Sync> FromRequestParts<S> for User {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApiError> {
        parts.extensions.get::<Caller>().cloned().map(Self).ok_or_else(unauthenticated)
    }
}

fn unauthenticated() -> ApiError {
    Error::Unauthorized("Missing or malformed Authorization header".into()).into()
}

async fn require(permission: Permission, request: Request, next: Next) -> Response {
    let allowed = match request.extensions().get::<Caller>() {
        Some(caller) => caller.require(permission).map_err(ApiError::from),
        None => Err(unauthenticated()),
    };
    match allowed {
        Ok(()) => next.run(request).await,
        Err(error) => error.into_response(),
    }
}

/// The filter of a method routes are declared with; anything else is a
/// programming error the build reports.
fn filter(method: &Method) -> MethodFilter {
    MethodFilter::try_from(method.clone()).unwrap_or(MethodFilter::TRACE)
}

impl Routes {
    fn add(mut self, method: &str, path: &str, auth: RouteAuth, service: MethodRouter<AppState>) -> Self {
        let info = RouteInfo { method: method.to_owned(), path: path.to_owned(), auth };
        self.0.push(Route { info, service });
        self
    }

    /// A route for callers with `permission`. The handler takes [`User`] when
    /// it needs to know who that is.
    pub fn user<H, T>(self, method: Method, path: &str, permission: Permission, handler: H) -> Self
    where
        H: Handler<T, AppState>,
        T: 'static,
    {
        self.user_with_limit(method, path, permission, BODY_LIMIT, handler)
    }

    /// Like [`Self::user`] for bodies of up to `limit` bytes.
    pub fn user_with_limit<H, T>(
        self,
        method: Method,
        path: &str,
        permission: Permission,
        limit: usize,
        handler: H,
    ) -> Self
    where
        H: Handler<T, AppState>,
        T: 'static,
    {
        let service = on(filter(&method), handler)
            .layer(DefaultBodyLimit::max(limit))
            .layer(from_fn(move |request, next| require(permission, request, next)));
        self.add(method.as_str(), path, RouteAuth::User(permission), service)
    }

    pub fn get<H: Handler<T, AppState>, T: 'static>(self, path: &str, handler: H) -> Self {
        self.user(Method::GET, path, Permission::Read, handler)
    }

    pub fn post<H: Handler<T, AppState>, T: 'static>(self, path: &str, handler: H) -> Self {
        self.user(Method::POST, path, Permission::Write, handler)
    }

    pub fn put<H: Handler<T, AppState>, T: 'static>(self, path: &str, handler: H) -> Self {
        self.user(Method::PUT, path, Permission::Write, handler)
    }

    pub fn delete<H: Handler<T, AppState>, T: 'static>(self, path: &str, handler: H) -> Self {
        self.user(Method::DELETE, path, Permission::Delete, handler)
    }

    /// A route whose handler authenticates the request. It works only at the
    /// paths `carrier_auth::public_paths` lists; elsewhere a user is asked for.
    pub fn open<F, R>(self, method: Method, path: &str, handler: F) -> Self
    where
        F: Fn(AppState, Request) -> R + Clone + Send + Sync + 'static,
        R: Future<Output = Result<Admitted, ApiError>> + Send + 'static,
    {
        self.open_with_limit(method, path, BODY_LIMIT, handler)
    }

    /// Like [`Self::open`] for bodies of up to `limit` bytes.
    pub fn open_with_limit<F, R>(self, method: Method, path: &str, limit: usize, handler: F) -> Self
    where
        F: Fn(AppState, Request) -> R + Clone + Send + Sync + 'static,
        R: Future<Output = Result<Admitted, ApiError>> + Send + 'static,
    {
        let service = open_service(Some(filter(&method)), limit, handler);
        self.add(method.as_str(), path, RouteAuth::Open, service)
    }

    /// An MCP endpoint: every method, at `path` and with a slash after it.
    pub fn open_mcp<F, R>(self, path: &str, handler: F) -> Self
    where
        F: Fn(AppState, Request) -> R + Clone + Send + Sync + 'static,
        R: Future<Output = Result<Admitted, ApiError>> + Send + 'static,
    {
        let service = open_service(None, BODY_LIMIT, handler);
        self.add("MCP", path, RouteAuth::Open, service)
    }

    /// MCP endpoints told apart by the rest of the path: every method,
    /// everything below `path`, which itself is not served.
    pub fn open_mcp_below<F, R>(self, path: &str, handler: F) -> Self
    where
        F: Fn(AppState, Request) -> R + Clone + Send + Sync + 'static,
        R: Future<Output = Result<Admitted, ApiError>> + Send + 'static,
    {
        let service = open_service(None, BODY_LIMIT, handler);
        self.add("MCP", &format!("{path}/{{*rest}}"), RouteAuth::Open, service)
    }

    /// Like [`Self::open`] for a WebSocket: the handler authenticates the
    /// request before it answers with the upgrade.
    pub fn open_socket<F, R>(self, path: &str, handler: F) -> Self
    where
        F: Fn(AppState, Request) -> R + Clone + Send + Sync + 'static,
        R: Future<Output = Result<Admitted, ApiError>> + Send + 'static,
    {
        let service = open_service(Some(MethodFilter::GET), BODY_LIMIT, handler);
        self.add("WEBSOCKET", path, RouteAuth::Open, service)
    }

    /// Give every handler `value`, to be taken as [`axum::Extension`]: the
    /// services of a plugin, which are not among [`Services`].
    pub fn provide<T: Clone + Send + Sync + 'static>(mut self, value: T) -> Self {
        for route in &mut self.0 {
            let service = std::mem::take(&mut route.service);
            route.service = service.layer(axum::Extension(value.clone()));
        }
        self
    }

    /// Answer all of them with 503 and `why`. They stay declared, so that it
    /// can be seen what there would be.
    pub fn switched_off(mut self, why: &'static str) -> Self {
        for route in &mut self.0 {
            let refuse = move |_: Request, _: Next| async move { ApiError::from(Error::Unavailable(why.into())) };
            route.service = std::mem::take(&mut route.service).layer(from_fn(refuse));
        }
        self
    }

    pub fn merge(mut self, other: Self) -> Self {
        self.0.extend(other.0);
        self
    }

    /// Put `prefix` before every path.
    pub fn under(mut self, prefix: &str) -> Self {
        for route in &mut self.0 {
            route.info.path = format!("{prefix}{}", route.info.path);
        }
        self
    }

    /// The routes by path. A route declared twice, or one path with different
    /// parameter names, is refused here; the router would panic.
    pub(super) fn by_path(self) -> Result<(Vec<RouteInfo>, ServicesByPath)> {
        let mut infos: Vec<RouteInfo> = Vec::new();
        let mut paths: BTreeMap<String, MethodRouter<AppState>> = BTreeMap::new();
        let mut shapes: BTreeMap<String, String> = BTreeMap::new();
        for Route { info, service } in self.0 {
            let used = shapes.entry(shape(&info.path)).or_insert_with(|| info.path.clone());
            if *used != info.path {
                return Err(Error::internal(format!("routes {used} and {} name one parameter differently", info.path)));
            }
            let clash = |other: &RouteInfo| {
                other.path == info.path
                    && (other.method == info.method || other.method == "MCP" || info.method == "MCP")
            };
            if infos.iter().any(clash) {
                return Err(Error::internal(format!("route {} {} is declared twice", info.method, info.path)));
            }
            let known = paths.remove(&info.path).unwrap_or_default();
            if info.method == "MCP" && !info.path.contains("{*") {
                paths.insert(format!("{}/", info.path), service.clone());
            }
            paths.insert(info.path.clone(), known.merge(service));
            infos.push(info);
        }
        Ok((infos, paths))
    }
}

/// `handler` as a method router for the methods of `filter`, or for all.
fn open_service<F, R>(filter: Option<MethodFilter>, limit: usize, handler: F) -> MethodRouter<AppState>
where
    F: Fn(AppState, Request) -> R + Clone + Send + Sync + 'static,
    R: Future<Output = Result<Admitted, ApiError>> + Send + 'static,
{
    let handler = move |State(state): State<AppState>, request: Request| handler(state, request);
    let service = match filter {
        Some(filter) => on(filter, handler),
        None => any(handler),
    };
    service.layer(DefaultBodyLimit::max(limit))
}

/// A path without its parameter names, as routing sees it.
pub fn shape(path: &str) -> String {
    let parts = path.split('/').map(|part| match part.strip_prefix('{') {
        Some(rest) if rest.starts_with('*') => "{*}",
        Some(_) => "{}",
        None => part,
    });
    parts.collect::<Vec<_>>().join("/")
}

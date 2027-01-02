use std::sync::Arc;

use axum::http::StatusCode;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::{Extension, Router};
use carrier_core::Result;

use super::error::ApiError;
use super::in_process::InProcess;
use super::routes::{RouteInfo, Routes};
use super::{layers, masking};
use crate::app::Services;

/// The router of a process, its routes for calls from inside, and what they are.
pub fn serve_routes(routes: Routes, app: Arc<Services>) -> Result<(Router, InProcess, Vec<RouteInfo>)> {
    let (infos, paths) = routes.by_path()?;
    let router = paths.into_iter().fold(Router::new(), |router, (path, service)| router.route(&path, service));
    let router =
        router.fallback(|| async { ApiError::status(StatusCode::NOT_FOUND, "Not Found") }).method_not_allowed_fallback(
            || async { ApiError::status(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed") },
        );
    let inside = InProcess::new(router.clone().with_state(Arc::clone(&app)));
    let router = router
        .layer(Extension(inside.clone()))
        // The last layer is the outermost.
        .layer(from_fn_with_state(Arc::clone(&app), layers::authenticate))
        .layer(from_fn(masking::mask_response))
        .layer(layers::cors(&app.settings.app.allowed_origins))
        .layer(from_fn(layers::log))
        .layer(from_fn_with_state(Arc::clone(&app), layers::notice_traffic))
        .with_state(app);
    Ok((router, inside, infos))
}

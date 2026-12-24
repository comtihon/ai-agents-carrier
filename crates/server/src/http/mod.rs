//! What every route shares: declaration with its permission, authentication,
//! request parsing, errors in the shape clients already read.

mod error;
mod in_process;
mod layers;
mod masking;
mod mcp;
mod parse;
mod proof;
mod routes;
mod serve;
mod violations;

pub(crate) use error::status_of;
pub use error::{ApiError, ApiResult, Violation};
pub use in_process::{segment, InProcess, Refused};
pub(crate) use layers::text as header_text;
pub use mcp::{McpServer, ToolService};
pub(crate) use parse::read_body;
pub use parse::{Choice, Json, Param, Params};
pub(crate) use proof::Evidence;
pub use proof::{Admitted, Proof};
pub use routes::{shape, RouteAuth, RouteInfo, Routes, User};
pub use serve::serve_routes;

use std::sync::Arc;

/// State of every handler.
pub type App = axum::extract::State<Arc<crate::app::Services>>;

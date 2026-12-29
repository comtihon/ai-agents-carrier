//! Domain models and ports of carrier.
//!
//! `model` holds what is stored and sent over the API; its serde form **is**
//! the wire and MongoDB format, shared with carrier-bridge and the Python
//! implementation. `ports` holds the traits the application needs from the
//! outside; adapters live in their own crates. Nothing here does I/O.

pub mod concurrency;
pub mod error;
pub mod integrations;
pub mod interrupt;
pub mod live;
pub mod model;
pub mod ports;
pub mod schema;
pub mod secret;
pub mod selection;
pub mod step;

pub use error::{Error, Result};
pub use serde_json::{json, Value};

/// A JSON object.
pub type Object = serde_json::Map<String, Value>;

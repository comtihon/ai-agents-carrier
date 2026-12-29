//! Guarded outbound HTTP, secret masking and the credentials carrier's own
//! identity mints.
//!
//! Every request carrier makes to a URL that a workflow, agent or data source
//! can influence goes through a guarded [`HttpClient`]. [`HttpClient::trusted`]
//! is only for URLs that come from the deployment's configuration.

pub mod binding;
pub mod child_env;
mod client;
pub mod egress;
pub mod gcp;
pub mod jws;
pub mod local_key;
pub mod mask;
mod proxy;
#[cfg(any(test, feature = "test-server"))]
pub mod test_keys;
#[cfg(any(test, feature = "test-server"))]
pub mod test_server;
mod token_cache;

pub use client::{HttpClient, HttpOptions};
pub use egress::EgressPolicy;
pub use token_cache::TokenCache;

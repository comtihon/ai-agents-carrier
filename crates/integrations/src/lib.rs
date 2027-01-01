//! Adapters for the external systems carrier talks to: one module per system,
//! each with its client, its settings, its step types and its admin use cases.
//!
//! Nothing here serves HTTP. Request and response bodies of the admin endpoints
//! are plain structs, so the server only authenticates, parses and routes.

#[cfg(all(feature = "test-upstreams", not(debug_assertions)))]
compile_error!(
    "the feature `test-upstreams` lets carrier reach services and repositories on this machine; it is for tests and \
     must not be in a release build"
);

pub mod gbrain;
pub mod git;
pub mod github;
pub mod llm;
pub mod mcp;
pub mod openhands;
pub mod pubsub;
pub mod repos;
pub mod sentry;
pub mod shared;
#[cfg(test)]
mod shipped_tests;
pub mod slack;
#[cfg(test)]
mod testing;

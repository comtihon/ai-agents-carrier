//! Adapters for the external systems carrier talks to: one module per system,
//! each with its client, its settings, its step types and its admin use cases.
//!
//! Nothing here serves HTTP. Request and response bodies of the admin endpoints
//! are plain structs, so the server only authenticates, parses and routes.

pub mod gbrain;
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

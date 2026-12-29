//! The carrier process: composition root, HTTP API and command line.
//!
//! [`app::App::build`] wires the crates together from a [`app::Foundation`]
//! (settings and connections) and the [`app::Plugin`]s of agents and
//! integrations; [`app::App::serve`] runs it.

pub mod app;
pub mod cli;
pub mod drafts;
pub mod http;
pub mod plugins;
mod routes;
pub mod sections;
mod spending;
pub mod stars;

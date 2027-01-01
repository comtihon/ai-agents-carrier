//! Agents anywhere behind one abstraction: runtimes that start and maintain
//! them, the ACP client, machines connected with acp-web-proxy, and the agent
//! step built on top.

pub mod acp;
pub mod callbacks;
pub mod cleanup;
pub mod concurrency;
pub mod conversations;
pub mod default_agent;
pub mod failure;
pub mod images;
pub mod inbox;
pub mod limits;
pub mod model;
pub mod models;
pub mod outcome;
pub mod pools;
pub mod ports;
pub mod progress;
pub mod quota;
pub mod runners;
pub mod runtimes;
pub mod setup;
pub mod step;
mod text;
pub mod tokens;
pub mod usage;

#[cfg(test)]
mod testing;

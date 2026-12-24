//! The HTTP API through its router, on the in-memory store.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod access;
mod agents;
mod agents_brokers;
mod agents_proxy;
mod binary;
mod chat;
mod dynamic;
mod golden;
mod integrations;
mod inventory;
mod lifecycle;
mod management;
mod mcp;
mod push_order;
mod release;
mod requests;
mod support;

//! The HTTP API through its router, on the in-memory store.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod access;
mod agents;
mod agents_brokers;
mod agents_files;
mod agents_local;
mod agents_machines;
mod agents_proxy;
mod agents_uploads;
mod agents_world;
mod approvers;
mod apps;
mod autoclean;
mod binary;
mod chat;
mod chat_assistant;
mod chat_assistant_secrets;
mod chat_rules;
mod chat_sessions;
mod chat_work;
mod chat_world;
mod concurrency;
mod dynamic;
mod examples;
mod golden;
mod integrations;
mod inventory;
mod lifecycle;
mod management;
mod mcp;
mod push_order;
mod release;
mod requests;
mod sections;
mod statistics;
mod support;

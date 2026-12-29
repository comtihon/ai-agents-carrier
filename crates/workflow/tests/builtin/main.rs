//! Real workflows with the real step types: only what lies outside carrier
//! (models, chat, scripts, data sources) is played by the tests.
//!
//! Every flow runs on the in-memory store and, when `CARRIER_TEST_MONGO_URI`
//! names a server, on MongoDB. `CARRIER_REQUIRE_MONGO=1` fails instead of
//! skipping.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod chaos;
mod concurrency;
mod database;
mod definitions;
mod flows;
mod outside;
mod queueing;
mod restarts;
mod world;

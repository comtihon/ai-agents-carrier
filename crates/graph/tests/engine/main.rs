//! Behaviour of the engine through its public API.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod branches;
mod control;
mod durability;
mod failures;
mod races;
mod replay;
mod routing;
mod sleeping;
mod sleeping_branches;
mod support;
mod suspension;

//! The `dynamic` step: a model plans a graph of jobs at run time, and carrier
//! executes, supervises and re-plans it.
//!
//! In layers, each of which knows only the ones before it:
//!
//! * [`config`] and [`record`]: what the author wrote and what is stored;
//! * `dag`: the rules of a plan, without I/O. Events go in; launches, stops
//!   and answers come out;
//! * [`meta`]: asks a model where rules do not suffice;
//! * `pass`: one look at the plan with both of them;
//! * [`job`] and `crew`: attempts, which are runs of their own;
//! * [`ledger`]: the tokens all of them used;
//! * `node`: the step in its workflow.
//!
//! The jobs are not nodes of a [`carrier_graph::Graph`]. That graph is fixed
//! while it runs, and its position is meaningful only against the graph it was
//! made for; a plan is rewired, extended and rewound while others of its jobs
//! work. What the engine does offer is used by the step as one node of it:
//! suspension for approvals and quota, recovery, retry and cancellation. The
//! plan is one record on the run, so there is one place to recover from.

mod casting;
mod checks;
pub mod config;
mod crew;
mod dag;
pub mod job;
pub mod ledger;
pub mod meta;
mod node;
pub mod outcome;
mod pass;
mod proposal;
mod quota;
pub mod record;
mod scope;
mod solution;
mod step;
mod text;

pub use config::DynamicConfig;
pub use crew::Pace;
pub use job::{DeployedAgents, JobAgent, JobTask};
pub use step::{Dynamic, DynamicDeps, Planner};

//! MCP: the tools of configured servers for carrier's own steps
//! ([`McpRegistry`]), and for agents that must not hold the credentials
//! ([`broker`]).

pub mod broker;
mod catalogue;
mod http;
mod protocol;
mod registry;
mod serve;
mod servers;
mod stdio;

pub use catalogue::{access_catalogue, candidates, AccessCatalogue, Candidate};
pub use http::HttpSession;
pub use protocol::{call_tool, list_tools, Rpc};
pub use registry::McpRegistry;
pub use serve::{respond, McpService};
pub use servers::{ApiKey, McpAuth, McpDeps, McpServer, McpServers, McpTransport, Narrowing, Upstream};

#[cfg(test)]
mod tests;

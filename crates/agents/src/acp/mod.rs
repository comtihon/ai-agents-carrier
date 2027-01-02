//! Carrier as a client of the Agent Client Protocol, spoken with agents behind
//! acp-web-proxy: in a pod carrier dials, or on a machine that dialled carrier.

pub mod connection;
mod files;
pub mod granted;
mod link;
mod mcp;
pub mod permission;
pub mod prompt;
pub(crate) mod session;
pub(crate) mod site;
pub(crate) mod summary;
pub mod transport;
pub mod turn;

pub use connection::{AcpError, Arrived, Connection, Event, Events};
pub use transport::{pipe, BoxSocket, Dial, DialError, Frame, FrameSocket, Opened, Restart, Resumption, WebSocketDial};

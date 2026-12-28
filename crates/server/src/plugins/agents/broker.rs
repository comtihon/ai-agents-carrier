//! The credential broker of this deployment.

use std::sync::Arc;

use carrier_auth::grants::GrantAuthority;
use carrier_integrations::mcp::broker::{Gate, LlmProxy, McpBroker};

use crate::app::Base;
use crate::plugins::Upstreams;

/// `MCP_BROKER_ENABLED` is on.
pub struct Broker {
    /// `None`: no integration gave it anything to forward to.
    pub services: Option<(McpBroker, LlmProxy)>,
}

impl Broker {
    /// `None` when the deployment hands credentials to agents directly.
    pub fn new(base: &Base, authority: &Arc<GrantAuthority>, upstreams: Option<&Upstreams>) -> Option<Self> {
        let config = &base.settings.agent_grants;
        if !config.broker_enabled {
            return None;
        }
        let services = upstreams.map(|to| {
            let gate = Gate::new(Arc::clone(authority), Arc::clone(&base.sender));
            let mcp = McpBroker::new(gate.clone(), to.mcp.clone(), base.store.key_values(), config.tools_cache);
            (mcp, LlmProxy::new(gate, to.llms.clone(), to.clients.clone()))
        });
        Some(Self { services })
    }
}

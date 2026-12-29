//! Stand-ins for services no plugin provides. Each refuses with the reason.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::{AgentAddon, AgentDefinition, Caller, Visibility, WorkflowDefinition};
use carrier_core::ports::{Llm, LlmProvider, McpTools, ToolSpec};
use carrier_core::{Error, Object, Result, Value};

use super::extensions::{AgentTargets, ManagedItems, RunnerTarget};

pub struct NoLlms;

impl LlmProvider for NoLlms {
    fn get(&self, provider: Option<&str>) -> Result<Arc<dyn Llm>> {
        let wanted = provider.map_or_else(|| "an LLM".to_owned(), |name| format!("LLM provider '{name}'"));
        Err(Error::Unavailable(format!("{wanted} is not available: this carrier has no LLM providers")))
    }

    fn names(&self) -> Vec<String> {
        Vec::new()
    }
}

pub struct NoMcp;

#[async_trait]
impl McpTools for NoMcp {
    async fn list(&self) -> Result<Vec<ToolSpec>> {
        Ok(Vec::new())
    }

    async fn call(&self, tool: &str, _: Object) -> Result<Value> {
        Err(Error::Unavailable(format!("cannot call the MCP tool '{tool}': this carrier has no MCP client")))
    }
}

pub struct NoTargets;

#[async_trait]
impl AgentTargets for NoTargets {
    async fn runner(&self, _: &Caller, _: &str) -> Result<Option<RunnerTarget>> {
        Ok(None)
    }

    async fn pool_exists(&self, _: &str) -> Result<bool> {
        Ok(false)
    }

    async fn agent_deleted(&self, _: &str) -> Result<()> {
        Ok(())
    }

    async fn check_addons(&self, _: &[AgentAddon]) -> Result<()> {
        Ok(())
    }

    async fn github_app_ready(&self) -> bool {
        false
    }
}

/// No repository manages anything: every item is an ordinary one.
pub struct NothingManaged;

#[async_trait]
impl ManagedItems for NothingManaged {
    async fn saving_agent(
        &self,
        _: &Caller,
        _: &AgentDefinition,
        _: &mut AgentDefinition,
        _: Option<Visibility>,
    ) -> Result<bool> {
        Ok(false)
    }

    async fn deleting_agent(&self, _: &Caller, _: &AgentDefinition) -> Result<()> {
        Ok(())
    }

    async fn saving_workflow(
        &self,
        _: &Caller,
        _: &WorkflowDefinition,
        _: &mut WorkflowDefinition,
        _: Option<Visibility>,
    ) -> Result<bool> {
        Ok(false)
    }

    async fn deleting_workflow(&self, _: &Caller, _: &WorkflowDefinition) -> Result<()> {
        Ok(())
    }
}

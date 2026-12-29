use std::sync::Arc;

use async_trait::async_trait;

use carrier_auth::access::Catalog;
use carrier_core::model::{Caller, DataRef, Owned, ResourceKind, Visibility};
use carrier_core::ports::{ByteStream, DataSourceCall, DataSources, OperationInfo, Repository};
use carrier_core::{Error, Result, Value};

use super::describe;
use crate::executor::Executor;
use crate::model::DataSourceDefinition;
use crate::risk::is_destructive;

/// Largest result a step may ask to have in its state.
const INLINE_BYTES: u64 = 8 * 1024 * 1024;

/// [`DataSources`] for workflow steps. What a workflow may call is checked on
/// every call, so a revoked grant stops the next one.
#[derive(Clone)]
pub struct WorkflowSources {
    stored: Arc<dyn Repository<DataSourceDefinition>>,
    catalog: Arc<Catalog>,
    executor: Executor,
}

impl WorkflowSources {
    /// `catalog` must include data sources and workflows.
    pub fn new(stored: Arc<dyn Repository<DataSourceDefinition>>, catalog: Arc<Catalog>, executor: Executor) -> Self {
        Self { stored, catalog, executor }
    }

    async fn find(&self, id: &str, operation: &str) -> Result<Arc<DataSourceDefinition>> {
        let source = self.stored.get(id).await?.ok_or_else(|| Error::not_found("Data source", id))?;
        if source.operation(operation).is_none() {
            return Err(Error::NotFound(format!("Data source '{id}' has no operation '{operation}'")));
        }
        Ok(Arc::new(source))
    }

    async fn allowed(&self, id: &str, operation: &str, workflow_id: &str) -> Result<Arc<DataSourceDefinition>> {
        let source = self.find(id, operation).await?;
        match self.catalog.get(ResourceKind::Workflow, workflow_id).await? {
            Some(workflow) => {
                let kind = ResourceKind::DataSource;
                self.catalog.check_use(&Caller::System, &workflow, kind, id, Some(operation)).await?;
            }
            // A workflow nobody knows has no owner to share anything with.
            None if source.ownership().visibility != Visibility::Public => {
                return Err(Error::not_found("Data source", id));
            }
            None => {}
        }
        Ok(source)
    }
}

#[async_trait]
impl DataSources for WorkflowSources {
    async fn call(&self, call: DataSourceCall) -> Result<Value> {
        let source = self.allowed(&call.source, &call.operation, &call.workflow_id).await?;
        let executor = self.executor.for_workflow(&call.workflow_id);
        if call.inline {
            let cap = Some(INLINE_BYTES);
            return executor.execute_value(&source, &call.operation, call.params, call.limit, cap).await;
        }
        Ok(executor.execute(&source, &call.operation, call.params, call.limit).await?.into_state())
    }

    async fn is_destructive(&self, source: &str, operation: &str) -> Result<bool> {
        let source = self.find(source, operation).await?;
        Ok(source.operation(operation).is_some_and(|op| is_destructive(&source, op)))
    }

    async fn preview(&self, call: DataSourceCall) -> Result<Value> {
        let source = self.allowed(&call.source, &call.operation, &call.workflow_id).await?;
        let plan = self.executor.preview(&source, &call.operation, call.params).await?;
        serde_json::to_value(plan).map_err(Error::internal)
    }

    async fn records(&self, reference: &Value) -> Result<ByteStream> {
        let reference =
            DataRef::of(reference).ok_or_else(|| Error::Invalid("not a reference to a data source result".into()))?;
        self.executor.streams().read(&reference).await
    }

    async fn describe(&self, source: &str, operation: &str, workflow_id: &str) -> Result<OperationInfo> {
        let source = self.allowed(source, operation, workflow_id).await?;
        let op = source.operation(operation).ok_or_else(|| Error::not_found("Operation", operation))?;
        Ok(describe(&source, op))
    }
}

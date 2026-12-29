use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use wiremock::MockServer;

use carrier_core::model::{Grant, GrantAccess, GranteeType, Run, Subject, WorkflowDefinition};
use carrier_core::ports::{Llm, RunStore};
use carrier_core::{json, Object, Value};
use carrier_store::memory::MemoryStore;

use super::*;
use crate::compute::ComputePolicy;
use crate::credentials::SecretStorage;
use crate::sheets::LibraryScript;
use crate::testing::{api, client, credentials, object, ok, seen, FakeLlm, MemoryStreams, Scripts};

mod agents;
mod send_check;
mod sheets;
mod sources;

/// Everything around the service: approvals answer `approve`, the listener and
/// the shelf count.
#[derive(Default)]
struct Around {
    approve: bool,
    asked: Mutex<Vec<ApprovalRequest>>,
    confirmed: Mutex<Vec<ApprovalRequest>>,
    changes: Mutex<usize>,
    scripts: Mutex<Vec<&'static str>>,
}

#[async_trait]
impl Approvals for Around {
    async fn ask(&self, request: ApprovalRequest) -> Result<Verdict> {
        self.asked.lock().unwrap().push(request);
        let status = if self.approve { "approved" } else { "rejected" };
        Ok(Verdict {
            case_id: "case-1".into(),
            approved: self.approve,
            status: status.into(),
            reason: "because".into(),
        })
    }

    async fn record_confirmed(&self, request: ApprovalRequest, _: &Caller) -> Result<()> {
        self.confirmed.lock().unwrap().push(request);
        Ok(())
    }
}

#[async_trait]
impl SourceListener for Around {
    async fn sources_changed(&self) -> Result<()> {
        *self.changes.lock().unwrap() += 1;
        Ok(())
    }
}

#[async_trait]
impl ScriptShelf for Around {
    async fn put(&self, script: LibraryScript) -> Result<()> {
        self.scripts.lock().unwrap().push(script.id);
        Ok(())
    }
}

struct OneLlm(Arc<FakeLlm>);

impl LlmProvider for OneLlm {
    fn get(&self, _: Option<&str>) -> Result<Arc<dyn Llm>> {
        Ok(self.0.clone())
    }

    fn names(&self) -> Vec<String> {
        vec!["unit".into()]
    }
}

struct World {
    service: DataSourceService,
    store: MemoryStore,
    around: Arc<Around>,
    llm: Arc<FakeLlm>,
}

impl World {
    async fn stored(&self, id: &str) -> DataSourceDefinition {
        self.service.parts.stored.get(id).await.unwrap().unwrap()
    }

    /// Put a definition into the database as it is.
    async fn put(&self, definition: Value) {
        self.service.parts.stored.put(&serde_json::from_value(definition).unwrap()).await.unwrap();
    }

    async fn workflow(&self, fields: Value) {
        let mut workflow: WorkflowDefinition =
            serde_json::from_value(json!({"id": fields["id"], "name": "w"})).unwrap();
        workflow.ownership = serde_json::from_value(fields).unwrap();
        self.store.repository::<WorkflowDefinition>().put(&workflow).await.unwrap();
    }

    fn tools(&self) -> AgentTools {
        let parts = &self.service.parts;
        AgentTools::new(
            parts.stored.clone(),
            parts.executor.clone(),
            parts.approvals.clone(),
            Arc::new(self.store.runs()),
        )
    }

    fn workflow_sources(&self) -> WorkflowSources {
        let parts = &self.service.parts;
        WorkflowSources::new(parts.stored.clone(), parts.catalog.clone(), parts.executor.clone())
    }
}

struct Setup {
    storage: SecretStorage,
    approve: bool,
    scripts: Scripts,
    policy: ComputePolicy,
    replies: Vec<String>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            storage: SecretStorage::Plaintext,
            approve: false,
            scripts: Scripts(Box::new(|_, _| Err(Error::Internal("no script expected".into())))),
            policy: ComputePolicy::default(),
            replies: Vec::new(),
        }
    }
}

impl Setup {
    fn build(self) -> World {
        let store = MemoryStore::new();
        let stored: Arc<dyn Repository<DataSourceDefinition>> = Arc::new(store.repository::<DataSourceDefinition>());
        let workflows: Arc<dyn Repository<WorkflowDefinition>> = Arc::new(store.repository::<WorkflowDefinition>());
        let around = Arc::new(Around { approve: self.approve, ..Around::default() });
        let llm = Arc::new(FakeLlm::new(self.replies));
        let credentials = Arc::new(credentials(self.storage));
        let streams = Arc::new(MemoryStreams::default());
        let service = DataSourceService::new(ServiceParts {
            catalog: Arc::new(Catalog::new(None).with(stored.clone()).with(workflows)),
            stored,
            directory: None,
            executor: Executor::new(client(), credentials.clone(), streams, Arc::new(self.scripts), self.policy),
            client: client(),
            credentials,
            llms: Arc::new(OneLlm(llm.clone())),
            mapping_model: MappingModel::default(),
            approvals: Some(around.clone()),
            shelf: Some(around.clone()),
            listener: Some(around.clone()),
        });
        World { service, store, around, llm }
    }
}

fn user(id: &str, permissions: &[Permission]) -> Caller {
    let subject = Subject {
        id: id.into(),
        name: Some(id.to_uppercase()),
        email: None,
        is_super_admin: false,
        approvals: Default::default(),
        team: None,
        roles: Default::default(),
    };
    Caller::User { subject, permissions: permissions.iter().copied().collect() }
}

fn admin(id: &str) -> Caller {
    user(id, &[Permission::Read, Permission::Write, Permission::Admin])
}

fn grant(kind: GranteeType, id: &str, access: GrantAccess) -> Value {
    json!(Grant {
        id: "g".into(),
        grantee_type: kind,
        grantee_id: id.into(),
        grantee_name: None,
        access,
        granted_by: None,
        granted_by_name: None,
        granted_at: None,
    })
}

/// A CRM: `list` reads, `purge` deletes what `list` returns.
async fn crm() -> MockServer {
    api(|r| ok(if r.method == "GET" { json!([{"id": 1}, {"id": 2}]) } else { json!({"done": r.path}) })).await
}

fn crm_source(server: &MockServer, fields: Value) -> Value {
    let mut source = json!({
        "id": "crm", "name": "CRM", "base_url": server.uri(), "operations": [
            {"name": "list", "path": "/rows", "description": "All rows"},
            {"name": "drop", "method": "DELETE", "path": "/rows/{params.id}", "params": [{"name": "id"}]},
            {"name": "purge", "method": "DELETE", "path": "/rows/{list.id}"},
        ],
    });
    source.as_object_mut().unwrap().extend(object(fields));
    source
}

fn body<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

fn text<T: std::fmt::Debug>(result: Result<T>) -> String {
    result.unwrap_err().to_string()
}

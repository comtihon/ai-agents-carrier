use std::collections::BTreeSet;
use std::sync::Arc;

use carrier_core::model::{
    AgentDefinition, Caller, Document, GrantAccess, GranteeType, Owned, Ownership, ResourceKind, TeamRole, Visibility,
    WorkflowDefinition,
};
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Result, Value};
use carrier_store::MemoryStore;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::*;
use crate::testing::{api_key, directory, member, super_admin, user, workflow};

mod grants;
mod kept;
mod races;
mod references;
mod scoped;

/// A data source with the operations `list` and, writing, `add`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Source {
    id: String,
    #[serde(flatten)]
    ownership: Ownership,
}

impl Document for Source {
    const COLLECTION: &'static str = "test_sources";
    const KIND: &'static str = "data source";

    fn id(&self) -> &str {
        &self.id
    }
}

impl Owned for Source {
    const RESOURCE: ResourceKind = ResourceKind::DataSource;

    fn ownership(&self) -> &Ownership {
        &self.ownership
    }

    fn ownership_mut(&mut self) -> &mut Ownership {
        &mut self.ownership
    }

    fn name(&self) -> &str {
        &self.id
    }

    fn stamp(&mut self, _: Option<&Self>, _: DateTime<Utc>) {}

    fn writing_operations(&self) -> BTreeSet<String> {
        ["add".to_owned()].into()
    }
}

struct Setup {
    store: MemoryStore,
    catalog: Arc<Catalog>,
    agents: Scoped<AgentDefinition>,
    workflows: Scoped<WorkflowDefinition>,
    sources: Scoped<Source>,
}

/// `ann` and `bob` are in team `red` (`lead` administers it), `eve` is in
/// `blue`, `dan` in none.
async fn setup() -> Setup {
    let store = MemoryStore::new();
    let directory = directory(&store);
    for team in ["red", "blue"] {
        let team = serde_json::from_value(json!({"id": team, "name": team})).unwrap();
        store.repository::<crate::directory::Team>().insert(&team).await.unwrap();
    }
    for (sub, team) in
        [("ann", Some("red")), ("bob", Some("red")), ("lead", Some("red")), ("eve", Some("blue")), ("dan", None)]
    {
        let role = if sub == "lead" { TeamRole::Admin } else { TeamRole::Member };
        directory.set_membership(sub, team.map(|t| (t, role))).await.unwrap();
    }
    let agents: Arc<dyn Repository<AgentDefinition>> = Arc::new(store.repository());
    let workflows: Arc<dyn Repository<WorkflowDefinition>> = Arc::new(store.repository());
    let sources: Arc<dyn Repository<Source>> = Arc::new(store.repository());
    let catalog = Catalog::new(Some(directory)).with(agents.clone()).with(workflows.clone()).with(sources.clone());
    let catalog = Arc::new(catalog);
    Setup {
        agents: Scoped::new(agents, catalog.clone()),
        workflows: Scoped::new(workflows, catalog.clone()),
        sources: Scoped::new(sources, catalog.clone()),
        catalog,
        store,
    }
}

fn ann() -> Caller {
    member("ann", "red", TeamRole::Member)
}

fn bob() -> Caller {
    member("bob", "red", TeamRole::Member)
}

fn eve() -> Caller {
    member("eve", "blue", TeamRole::Member)
}

fn lead() -> Caller {
    member("lead", "red", TeamRole::Admin)
}

fn agent(id: &str) -> AgentDefinition {
    serde_json::from_value(json!({"id": id, "name": id})).unwrap()
}

fn source(id: &str) -> Source {
    Source { id: id.into(), ownership: Ownership::default() }
}

fn scope(visibility: Visibility) -> ScopeRequest {
    ScopeRequest { visibility: Some(visibility), team_id: None }
}

const UNSAID: ScopeRequest = ScopeRequest { visibility: None, team_id: None };

/// `<status> <text>` of a refusal.
fn text<T: std::fmt::Debug>(result: Result<T>) -> String {
    let error = result.unwrap_err();
    let status = match &error {
        Error::Forbidden(_) => 403,
        Error::NotFound(_) => 404,
        Error::Conflict(_) => 409,
        Error::Invalid(_) => 422,
        other => panic!("{other:?}"),
    };
    format!("{status} {error}")
}

fn assert_refused<T: std::fmt::Debug>(result: Result<T>, expected: &str) {
    let text = text(result);
    assert!(text.starts_with(expected), "{text} / {expected}");
}

fn uses_agent(id: &str) -> Value {
    json!([{"id": "s", "type": "claude-agent", "agent_id": id}])
}

fn calls(source: &str, operation: &str) -> Value {
    json!([{"id": "s", "type": "data_source", "source": source, "operation": operation}])
}

fn runs(workflow: &str) -> Value {
    json!([{"id": "s", "type": "workflow", "workflow_id": workflow}])
}

fn to(grantee_type: GranteeType, id: &str, access: GrantAccess) -> GrantRequest {
    GrantRequest { grantee_type, grantee_id: id.into(), access }
}

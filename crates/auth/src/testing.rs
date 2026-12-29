//! Shared by the tests of this crate.

use std::sync::Arc;

use carrier_core::model::{Caller, Permission, Subject, TeamRole, WorkflowDefinition};
use carrier_core::{json, Value};
use carrier_store::MemoryStore;

use crate::directory::Directory;

const WRITER: [Permission; 4] = [Permission::Access, Permission::Read, Permission::Write, Permission::Delete];

pub fn subject(id: &str) -> Subject {
    Subject {
        id: id.into(),
        name: Some(id.to_uppercase()),
        email: Some(format!("{id}@example.com")),
        is_super_admin: false,
        approvals: Default::default(),
        team: None,
        roles: Default::default(),
    }
}

pub fn user(id: &str) -> Caller {
    Caller::User { subject: subject(id), permissions: WRITER.into() }
}

pub fn member(id: &str, team: &str, role: TeamRole) -> Caller {
    let subject = Subject { team: Some((team.into(), role)), ..subject(id) };
    Caller::User { subject, permissions: WRITER.into() }
}

pub fn super_admin(id: &str) -> Caller {
    Caller::User { subject: Subject { is_super_admin: true, ..subject(id) }, permissions: WRITER.into() }
}

pub fn api_key() -> Caller {
    Caller::ApiKey { permissions: WRITER.into() }
}

pub fn directory(store: &MemoryStore) -> Arc<Directory> {
    Arc::new(Directory::new(Arc::new(store.repository()), Arc::new(store.repository())))
}

/// Let `time` pass at once. The clock is stopped only for that: a stopped one
/// would run into timeouts while waiting for the network or a thread.
pub async fn skip(time: std::time::Duration) {
    tokio::time::pause();
    tokio::time::advance(time).await;
    tokio::time::resume();
}

/// A workflow with these steps.
pub fn workflow(id: &str, steps: Value) -> WorkflowDefinition {
    serde_json::from_value(json!({"id": id, "name": id, "steps": steps})).unwrap()
}

/// Tokens made by the Python implementation and one public device key. Tokens
/// that look like JWTs are stored in parts, for secret scanners.
pub fn vectors() -> Value {
    serde_json::from_str(include_str!("testdata/vectors.json")).unwrap()
}

pub fn joined(parts: &Value) -> String {
    let parts: Vec<_> = parts.as_array().unwrap().iter().map(|p| p.as_str().unwrap()).collect();
    parts.join(".")
}

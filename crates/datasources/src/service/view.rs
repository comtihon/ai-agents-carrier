use std::sync::Arc;

use serde::Serialize;

use carrier_auth::access::CallerFields;
use carrier_auth::directory::TeamNames;
use carrier_auth::visibility::{can_change_visibility, granted};
use carrier_core::model::{Caller, GrantAccess, GranteeType, Owned, ResourceKind, Visibility};
use carrier_core::{Error, Object, Result, Value};

use super::DataSourceService;
use crate::credentials::REDACTED_SECRET;
use crate::model::{DataSourceDefinition, SourceKind};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OperationSummary {
    pub name: String,
    pub method: String,
}

/// A source in a list: without `auth`, not even redacted, and without the
/// schemas that are most of its size.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SourceSummary {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub kind: SourceKind,
    pub base_url: String,
    pub operations: Vec<OperationSummary>,
    pub visibility: Visibility,
    pub owner_id: Option<String>,
    pub owner_name: Option<String>,
    pub team_id: Option<String>,
    #[serde(flatten)]
    pub caller: CallerFields,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub granted_to_workflow: Option<GrantAccess>,
}

fn is_empty(value: &Value) -> bool {
    value.is_null() || value.as_str() == Some("")
}

/// Hide the secret of an auth block. Names of references are no secrets.
fn redact(auth: &mut Object) {
    for field in ["token", "password", "value"] {
        if let Some(secret) = auth.get_mut(field) {
            *secret = REDACTED_SECRET.into();
        }
    }
    if auth.get("secret_enc").is_some_and(|v| !is_empty(v)) {
        auth.insert("secret_enc".into(), REDACTED_SECRET.into());
    }
    for field in ["from_config", "secret_ref", "secret_enc", "bound_host"] {
        if auth.get(field).is_some_and(Value::is_null) {
            auth.shift_remove(field);
        }
    }
}

fn workflow_grant(source: &DataSourceDefinition, workflow_id: Option<&str>) -> Option<GrantAccess> {
    granted(&source.ownership, GranteeType::Workflow, workflow_id.filter(|id| !id.is_empty())?)
}

impl DataSourceService {
    async fn teams(&self) -> Result<TeamNames> {
        match &self.parts.directory {
            Some(directory) => directory.team_names().await,
            None => Ok(Arc::default()),
        }
    }

    /// A definition as the caller may read it. Who else holds a grant is shown
    /// only to whoever may share it.
    fn present(
        caller: &Caller,
        source: &DataSourceDefinition,
        workflow_id: Option<&str>,
        teams: &TeamNames,
    ) -> Result<Object> {
        let object = |value: Value| match value {
            Value::Object(fields) => Ok(fields),
            _ => Err(Error::Internal("a definition is not an object".into())),
        };
        let mut shown = object(serde_json::to_value(source).map_err(Error::internal)?)?;
        if let Some(auth) = shown.get_mut("auth").and_then(Value::as_object_mut) {
            redact(auth);
        }
        let fields = CallerFields::of(caller, source.standing(), teams);
        shown.extend(object(serde_json::to_value(fields).map_err(Error::internal)?)?);
        if !can_change_visibility(caller, source.standing()) {
            shown.shift_remove("grants");
        }
        if let Some(access) = workflow_grant(source, workflow_id) {
            shown.insert("granted_to_workflow".into(), serde_json::to_value(access).map_err(Error::internal)?);
        }
        Ok(shown)
    }

    pub(super) async fn view(&self, caller: &Caller, source: &DataSourceDefinition) -> Result<Object> {
        Self::present(caller, source, None, &self.teams().await?)
    }

    /// What the caller sees, and with a workflow they can see also what is
    /// granted to that workflow.
    async fn visible(&self, caller: &Caller, workflow_id: Option<&str>) -> Result<Vec<DataSourceDefinition>> {
        let mut sources = self.scoped.list(caller).await?;
        if let Some(id) = self.known_workflow(caller, workflow_id).await? {
            sources.extend(self.scoped.granted_to_workflow(caller, id).await?);
        }
        Ok(sources)
    }

    async fn known_workflow<'a>(&self, caller: &Caller, workflow_id: Option<&'a str>) -> Result<Option<&'a str>> {
        let Some(id) = workflow_id.filter(|id| !id.is_empty()) else { return Ok(None) };
        let workflow = self.parts.catalog.get(ResourceKind::Workflow, id).await?;
        Ok(workflow.filter(|w| carrier_auth::visibility::can_see(caller, w.standing())).map(|_| id))
    }

    /// `GET /datasources`.
    pub async fn list(&self, caller: &Caller, workflow_id: Option<&str>) -> Result<Vec<Object>> {
        let teams = self.teams().await?;
        let sources = self.visible(caller, workflow_id).await?;
        sources.iter().map(|source| Self::present(caller, source, workflow_id, &teams)).collect()
    }

    /// `GET /datasources?view=summary`.
    pub async fn summaries(&self, caller: &Caller, workflow_id: Option<&str>) -> Result<Vec<SourceSummary>> {
        let teams = self.teams().await?;
        let summary = |source: DataSourceDefinition| SourceSummary {
            caller: CallerFields::of(caller, source.standing(), &teams),
            granted_to_workflow: workflow_grant(&source, workflow_id),
            id: source.id,
            name: source.name,
            description: source.description,
            kind: source.kind,
            base_url: source.base_url,
            operations: source
                .operations
                .into_iter()
                .map(|op| OperationSummary { name: op.name, method: op.method })
                .collect(),
            visibility: source.ownership.visibility,
            owner_id: source.ownership.owner_id,
            owner_name: source.ownership.owner_name,
            team_id: source.ownership.team_id,
        };
        Ok(self.visible(caller, workflow_id).await?.into_iter().map(summary).collect())
    }

    /// `GET /datasources/{id}`: also one granted to a workflow the caller sees.
    pub async fn get(&self, caller: &Caller, id: &str, workflow_id: Option<&str>) -> Result<Object> {
        let source = match self.known_workflow(caller, workflow_id).await? {
            Some(workflow) => self.scoped.find_for_workflow(caller, workflow, id).await?,
            None => self.scoped.find(caller, id).await?,
        };
        let source = source.ok_or_else(|| Error::not_found("Data source", id))?;
        Self::present(caller, &source, workflow_id, &self.teams().await?)
    }
}

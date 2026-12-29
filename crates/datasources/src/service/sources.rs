use std::collections::BTreeMap;

use serde::Deserialize;

use carrier_auth::access::ScopeRequest;
use carrier_core::model::{Caller, Visibility};
use carrier_core::{Error, Object, Result, Value};

use super::bindings::adopt;
use super::{require_admin, DataSourceService};
use crate::credentials::{check_kept, stored_auth};
use crate::model::{
    validate_bindings, validate_operations, BigQuerySpec, CachePolicy, DataSourceDefinition, OperationDefinition,
    PubSubSpec, RetryPolicy, SheetBinding, SourceKind,
};
use crate::sheets::set_bindings;

/// Body of `POST /datasources`. An `auth` block holds the secret itself, or
/// names it with `from_config` / `secret_ref`.
#[derive(Debug, Clone, Deserialize)]
pub struct CreateSource {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub kind: SourceKind,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub auth: Option<Value>,
    #[serde(default)]
    pub default_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub operations: Vec<OperationDefinition>,
    #[serde(default)]
    pub bigquery: Option<BigQuerySpec>,
    #[serde(default)]
    pub cache: Option<CachePolicy>,
    #[serde(default)]
    pub timeout_seconds: Option<f64>,
    #[serde(default)]
    pub retries: Option<RetryPolicy>,
    #[serde(default)]
    pub max_result_bytes: Option<i64>,
    /// The system it belongs to, instead of the one found out.
    #[serde(default)]
    pub cluster: Option<String>,
    #[serde(default)]
    pub visibility: Option<Visibility>,
    #[serde(default)]
    pub team_id: Option<String>,
}

/// Body of `PUT /datasources/{id}`; what is absent or null stays as stored.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct UpdateSource {
    pub name: Option<String>,
    pub description: Option<String>,
    pub kind: Option<SourceKind>,
    pub base_url: Option<String>,
    /// The redaction placeholder keeps the stored secret of the same type.
    pub auth: Option<Value>,
    pub default_headers: Option<BTreeMap<String, String>>,
    pub operations: Option<Vec<OperationDefinition>>,
    /// Replaces all of them. Their generated code is never taken from here.
    pub bindings: Option<Vec<SheetBinding>>,
    pub pubsub: Option<PubSubSpec>,
    pub bigquery: Option<BigQuerySpec>,
    pub cache: Option<CachePolicy>,
    pub timeout_seconds: Option<f64>,
    pub retries: Option<RetryPolicy>,
    pub max_result_bytes: Option<i64>,
    /// Empty: find it out again.
    pub cluster: Option<String>,
    pub visibility: Option<Visibility>,
    pub team_id: Option<String>,
}

fn set<T>(field: &mut T, given: Option<T>) {
    if let Some(value) = given {
        *field = value;
    }
}

const CLUSTER_MAX_CHARS: usize = 80;

/// The name of a cluster as it is stored; an empty one is none.
fn cluster(named: Option<String>) -> Result<Option<String>> {
    let named = named.map(|name| name.trim().to_owned()).filter(|name| !name.is_empty());
    if named.as_ref().is_some_and(|name| name.chars().count() > CLUSTER_MAX_CHARS) {
        return Err(Error::Invalid(format!("`cluster` may have at most {CLUSTER_MAX_CHARS} characters")));
    }
    Ok(named)
}

impl DataSourceService {
    /// Everything that can be wrong with a definition besides its credential.
    pub(super) async fn check(&self, source: &DataSourceDefinition) -> Result<()> {
        if source.kind == SourceKind::Pubsub {
            return Err(Error::Invalid(
                "Pub/Sub topics are events now — use /events instead of a pubsub data source".into(),
            ));
        }
        validate_operations(source)?;
        if source.kind == SourceKind::Bigquery {
            return Ok(());
        }
        self.parts.client.definition_url_error(&source.base_url).await.map_or(Ok(()), |why| Err(Error::Invalid(why)))
    }

    /// `POST /datasources`.
    pub async fn create(&self, caller: &Caller, body: CreateSource) -> Result<Object> {
        require_admin(caller)?;
        if self.scoped.find(caller, &body.id).await?.is_some() {
            return Err(Error::Conflict(format!("Data source '{}' already exists", body.id)));
        }
        let credentials = &self.parts.credentials;
        let mut source = DataSourceDefinition::new(body.id, body.kind, body.base_url);
        if let Some(raw) = &body.auth {
            source.auth = credentials.accept(raw, &source.base_url, None).await?;
        }
        source.name = body.name;
        source.description = body.description;
        source.default_headers = body.default_headers;
        source.operations = body.operations;
        source.bigquery = body.bigquery;
        set(&mut source.cache, body.cache);
        set(&mut source.timeout_seconds, body.timeout_seconds);
        set(&mut source.retries, body.retries);
        set(&mut source.max_result_bytes, body.max_result_bytes);
        source.cluster_override = cluster(body.cluster)?;
        self.check(&source).await?;
        credentials.protect(&mut source.auth, &source.base_url).await?;
        let scope = ScopeRequest { visibility: body.visibility, team_id: body.team_id };
        let saved = self.scoped.create(caller, source, &scope).await?;
        self.changed().await;
        self.view(caller, &saved).await
    }

    /// `PUT /datasources/{id}`.
    pub async fn update(&self, caller: &Caller, id: &str, body: UpdateSource) -> Result<Object> {
        let scope = ScopeRequest { visibility: body.visibility, team_id: body.team_id.clone() };
        let saved = self.change(caller, id, &scope, |_| body.clone()).await?;
        self.view(caller, &saved).await
    }

    /// Apply what `body` makes of the stored definition, on the version it was
    /// made of: a credential must not be kept for an address that someone else
    /// just replaced.
    pub(super) async fn change(
        &self,
        caller: &Caller,
        id: &str,
        scope: &ScopeRequest,
        body: impl Fn(&DataSourceDefinition) -> UpdateSource + Send + Sync,
    ) -> Result<DataSourceDefinition> {
        require_admin(caller)?;
        let changed = |stored: DataSourceDefinition| {
            let body = body(&stored);
            self.merged(stored, body)
        };
        let saved = self.scoped.edit(caller, id, scope, changed).await?;
        self.changed().await;
        Ok(saved)
    }

    async fn merged(&self, stored: DataSourceDefinition, body: UpdateSource) -> Result<DataSourceDefinition> {
        let mut next = stored.clone();
        set(&mut next.name, body.name);
        set(&mut next.kind, body.kind);
        set(&mut next.base_url, body.base_url);
        set(&mut next.default_headers, body.default_headers);
        set(&mut next.operations, body.operations);
        set(&mut next.cache, body.cache);
        set(&mut next.timeout_seconds, body.timeout_seconds);
        set(&mut next.retries, body.retries);
        set(&mut next.max_result_bytes, body.max_result_bytes);
        if body.cluster.is_some() {
            next.cluster_override = cluster(body.cluster)?;
        }
        next.description = body.description.or(next.description);
        next.pubsub = body.pubsub.or(next.pubsub);
        next.bigquery = body.bigquery.or(next.bigquery);

        // Bound to the address it was stored with, not to the one just given.
        let kept = stored_auth(&stored);
        next.auth = match &body.auth {
            Some(raw) => self.parts.credentials.accept(raw, &next.base_url, Some(&kept)).await?,
            None => kept,
        };
        check_kept(&stored, &next)?;
        // Compiled again even when only `operations` was sent: that list
        // replaces the compiled ones too.
        let bindings = match body.bindings {
            Some(sent) => sent
                .into_iter()
                .map(|b| {
                    let old = stored.binding(&b.name);
                    adopt(b, old)
                })
                .collect(),
            None => next.bindings.clone(),
        };
        if !(bindings.is_empty() && next.bindings.is_empty()) {
            validate_bindings(&bindings)?;
            set_bindings(&mut next, bindings);
        }
        self.check(&next).await?;
        self.parts.credentials.protect(&mut next.auth, &next.base_url).await?;
        Ok(next)
    }

    /// `DELETE /datasources/{id}`.
    pub async fn delete(&self, caller: &Caller, id: &str) -> Result<()> {
        self.scoped.delete(caller, id).await?;
        self.changed().await;
        Ok(())
    }
}

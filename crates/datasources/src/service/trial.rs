use std::sync::Arc;

use serde::{Deserialize, Serialize};

use carrier_auth::access::{operation_denied, Resource};
use carrier_auth::visibility::{caller_grant, can_edit, can_see_natively};
use carrier_core::model::{Caller, Owned};
use carrier_core::ports::{ChatMessage, ChatRequest, ChatRole};
use carrier_core::{Error, Object, Result, Value};
use carrier_expr::python_str;

use super::{describe, ApprovalRequest, DataSourceService};
use crate::credentials::{check_kept, stored_auth};
use crate::model::{CachePolicy, DataSourceDefinition, OperationDefinition, SourceKind};
use crate::risk::{is_destructive, operation_writes, DestructivePlan};
use crate::sample::editor_sample;

/// Records fetched by a call that only reads: the editor shows three.
const SAMPLE_RECORDS: u64 = 3;

const fn timeout() -> f64 {
    30.0
}

/// Body of `POST /datasources/try-operation`: a draft that need not be saved.
#[derive(Debug, Clone, Deserialize)]
pub struct TrialRequest {
    pub base_url: String,
    #[serde(default)]
    pub kind: SourceKind,
    /// Absent, or with the redaction placeholder: the secret of `source_id`.
    #[serde(default)]
    pub auth: Option<Value>,
    #[serde(default)]
    pub source_id: Option<String>,
    /// All of the draft's operations: templates may refer to siblings.
    #[serde(default)]
    pub operations: Vec<OperationDefinition>,
    pub operation: String,
    #[serde(default)]
    pub params: Object,
    #[serde(default = "timeout")]
    pub timeout_seconds: f64,
    /// The user has seen what a destructive operation affects and goes on.
    #[serde(default)]
    pub confirm_destructive: bool,
}

/// What the user has to confirm.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConfirmationNeeded {
    pub operation: String,
    pub method: String,
    pub affected_rows: u64,
    pub targets: Vec<String>,
    pub affected_sample: Vec<String>,
}

/// Outcome of a trial; `status` is `ok`, `error` or `confirmation_required`.
/// An API that fails is an outcome, not a failure of the request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrialReply {
    pub status: &'static str,
    pub error: Option<String>,
    /// A sample of the raw response.
    pub api_output: Option<Value>,
    /// A JMESPath expression a model suggests for it.
    pub suggested_mapping: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive: Option<ConfirmationNeeded>,
}

impl TrialReply {
    fn new(status: &'static str) -> Self {
        Self { status, error: None, api_output: None, suggested_mapping: None, destructive: None }
    }

    fn failed(error: String) -> Self {
        Self { error: Some(error), ..Self::new("error") }
    }
}

/// The operation as sent, one page of it, without what shapes the answer.
fn raw(op: &OperationDefinition) -> OperationDefinition {
    OperationDefinition { mapping: None, response_schema: None, paginate: None, ..op.clone() }
}

/// What a grant of the stored source covers. An operation the caller changed
/// is judged by what it does, not by the draft's own `destructive: false`,
/// also when it would only run as an input of the one tried.
fn check_grant(
    caller: &Caller,
    stored: &DataSourceDefinition,
    draft: &DataSourceDefinition,
    operation: &str,
) -> Result<()> {
    let standing = stored.standing();
    if can_edit(caller, standing) || can_see_natively(caller, standing) {
        return Ok(());
    }
    let mut judged = draft.clone();
    let changed = |op: &OperationDefinition| stored.operation(&op.name) != Some(op);
    judged.operations.iter_mut().filter(|op| changed(op)).for_each(|op| op.destructive = None);
    let names = judged.operations.iter().filter(|op| op.name == operation || changed(op)).map(|op| op.name.as_str());
    let (resource, access) = (Resource::of(&judged), caller_grant(caller, &stored.ownership));
    match names.filter_map(|name| operation_denied(&resource, name, access)).next() {
        Some(why) => Err(Error::Forbidden(why)),
        None => Ok(()),
    }
}

impl DataSourceService {
    /// `POST /datasources/try-operation`.
    pub async fn try_operation(&self, caller: &Caller, request: TrialRequest) -> Result<TrialReply> {
        let stored = match request.source_id.as_deref().filter(|id| !id.is_empty()) {
            Some(id) => self.scoped.find(caller, id).await?,
            None => None,
        };
        let kept = stored.as_ref().map(stored_auth);
        let id = request.source_id.filter(|id| !id.is_empty()).unwrap_or_else(|| "__try__".into());
        let mut draft = DataSourceDefinition::new(id, request.kind, request.base_url);
        draft.auth = match (&request.auth, kept) {
            (Some(raw), kept) => self.parts.credentials.accept(raw, &draft.base_url, kept.as_ref()).await?,
            (None, kept) => kept.unwrap_or_default(),
        };
        if let Some(stored) = &stored {
            check_kept(stored, &draft)?;
        }
        self.parts.credentials.check_principal(&draft.auth)?;
        draft.operations = request.operations;
        draft.timeout_seconds = request.timeout_seconds;
        draft.bigquery = stored.as_ref().and_then(|s| s.bigquery.clone());
        // Never served from, nor put into, the shared cache.
        draft.cache = CachePolicy { ttl_seconds: 0, ..CachePolicy::default() };
        self.check(&draft).await?;

        let name = request.operation;
        let Some(op) = draft.operation(&name).cloned() else {
            return Err(Error::Invalid(format!("Unknown operation '{name}'")));
        };
        if let Some(stored) = &stored {
            check_grant(caller, stored, &draft, &name)?;
        }
        let draft = Arc::new(draft);
        if let Some(reply) = self.gate(caller, &draft, &op, &request.params, request.confirm_destructive).await? {
            return Ok(reply);
        }

        let limit = (!operation_writes(&draft, &op)).then_some(SAMPLE_RECORDS);
        let mut trial = DataSourceDefinition::clone(&draft);
        trial.operations.iter_mut().filter(|o| o.name == name).for_each(|o| *o = raw(o));
        let output = match self.parts.executor.execute_value(&trial.into(), &name, request.params, limit, None).await {
            Ok(output) => editor_sample(&output),
            Err(error) => return Ok(TrialReply::failed(error.to_string())),
        };
        let suggested_mapping = self.suggest_mapping(&output).await;
        Ok(TrialReply { api_output: Some(output), suggested_mapping, ..TrialReply::new("ok") })
    }

    /// The approver is the person trying it out, so a destructive operation
    /// takes two calls: the first says what it affects, the second confirms.
    /// `None` = go on.
    async fn gate(
        &self,
        caller: &Caller,
        draft: &Arc<DataSourceDefinition>,
        op: &OperationDefinition,
        params: &Object,
        confirmed: bool,
    ) -> Result<Option<TrialReply>> {
        let Some(approvals) = self.parts.approvals.as_ref().filter(|_| is_destructive(draft, op)) else {
            return Ok(None);
        };
        let plan = match self.parts.executor.preview(draft, &op.name, params.clone()).await {
            Ok(plan) => plan,
            Err(e) => return Ok(Some(TrialReply::failed(format!("Could not work out what this would delete: {e}")))),
        };
        if plan.affected_rows < 1 {
            return Ok(None);
        }
        if !confirmed {
            let DestructivePlan { affected_rows, targets, sample, .. } = plan;
            let needed = ConfirmationNeeded {
                operation: op.name.clone(),
                method: op.verb(),
                affected_rows,
                targets,
                affected_sample: sample.iter().map(python_str).collect(),
            };
            return Ok(Some(TrialReply { destructive: Some(needed), ..TrialReply::new("confirmation_required") }));
        }
        let request = ApprovalRequest {
            source_id: draft.id.clone(),
            operation: op.name.clone(),
            info: describe(draft, op),
            params: params.clone(),
            plan,
            workflow_id: String::new(),
            run_id: String::new(),
            agent_id: String::new(),
        };
        approvals.record_confirmed(request, caller).await?;
        Ok(None)
    }

    /// Only a convenience: any failure means no suggestion.
    async fn suggest_mapping(&self, sample: &Value) -> Option<String> {
        let model = &self.parts.mapping_model;
        let prompt = format!(
            "You are helping configure a REST/GraphQL data source. Below is a sample of the raw JSON response of one \
             API operation (arrays and long strings are truncated).\n\nSample response:\n{sample}\n\nCompose a single \
             JMESPath expression that extracts the main list of items (or the main payload object) and maps each item \
             to its most useful fields, for example: content[].{{id: id, number: voucherNumber}}. Reply with ONLY the \
             JMESPath expression on one line — no explanation, no code fences."
        );
        let request = ChatRequest {
            model: model.model.clone(),
            messages: vec![ChatMessage::new(ChatRole::User, prompt)],
            max_tokens: Some(300),
            ..ChatRequest::default()
        };
        let answer = match self.parts.llms.get(model.provider.as_deref()) {
            Ok(llm) => llm.chat(request).await,
            Err(error) => Err(error),
        };
        match answer {
            Ok(answer) => expression(&answer.message.content),
            Err(error) => {
                tracing::warn!(%error, "no mapping suggested");
                None
            }
        }
    }
}

/// The JMESPath expression of a reply, without the fence or label some models
/// add; `None` when it does not compile.
fn expression(reply: &str) -> Option<String> {
    let text = reply.trim().trim_matches('`').trim();
    let labelled = text.get(..8).is_some_and(|label| label.eq_ignore_ascii_case("jmespath"));
    let text = if labelled { text[8..].trim_start_matches([':', ' ', '\n']) } else { text };
    let line = text.lines().next()?.trim();
    (!line.is_empty() && jmespath::compile(line).is_ok()).then(|| line.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_expression_that_compiles_is_suggested() {
        for (reply, expected) in [
            ("items[].{id: id}", Some("items[].{id: id}")),
            ("```jmespath\nitems[].id\n```", Some("items[].id")),
            ("JMESPath: items\nbecause …", Some("items")),
            ("here you go: [", None),
            ("", None),
            ("``", None),
        ] {
            assert_eq!(expression(reply).as_deref(), expected, "{reply}");
        }
    }
}

//! Operations as MCP tools of `/mcp/datasources`.

use std::collections::BTreeMap;
use std::sync::Arc;

use carrier_auth::grants::DatasourceGrant;
use carrier_core::ports::{Repository, RunStore, ToolSpec};
use carrier_core::{json, Error, Object, Result, Value};

use super::{describe, ApprovalRequest, Approvals};
use crate::executor::{Executor, Output};
use crate::model::{DataSourceDefinition, OperationDefinition, SourceKind};
use crate::response::{binary_record, BINARY_MAX_BYTES};
use crate::risk::{is_destructive, operation_writes};
use crate::template::{references, PARAMS};

/// Largest result returned to an agent; past it there is only a sample.
const INLINE_BYTES: u64 = 64 * 1024;
/// A picture may be larger: base64 plus the few other fields of its record.
const BINARY_BYTES: u64 = BINARY_MAX_BYTES * 4 / 3 + 4096;

/// What a tool call returns.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolAnswer {
    /// One text block of JSON. Failures are `{"error": …}`.
    Json(Value),
    /// A text block with the metadata and an image block.
    Image { metadata: Value, mime_type: String, data_base64: String },
}

/// The tools an agent, or carrier's own MCP client, gets.
#[derive(Clone)]
pub struct AgentTools {
    sources: Arc<dyn Repository<DataSourceDefinition>>,
    executor: Executor,
    approvals: Option<Arc<dyn Approvals>>,
    runs: Arc<dyn RunStore>,
}

fn tool_name(source: &str, operation: &str) -> String {
    let clean = |text: &str| {
        let mut out = String::new();
        for c in text.chars() {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                out.push(c);
            } else if !out.ends_with('\u{0}') {
                out.push('\u{0}');
            }
        }
        out.replace('\u{0}', "_")
    };
    format!("ds_{}_{}", clean(source), clean(operation))
}

/// Whether caller input is spliced into a GraphQL document. Whoever may call
/// such an operation can rewrite the query, so it is no tool; in `variables`
/// the input is data.
fn rewritable(source: &DataSourceDefinition, op: &OperationDefinition) -> bool {
    let document = OperationDefinition { query: op.query.clone(), ..OperationDefinition::new("", "GET") };
    source.kind == SourceKind::Graphql && references(&document).iter().any(|r| r.head == PARAMS)
}

/// Leads with what the operation can do: that decides how a model treats it.
fn description(source: &DataSourceDefinition, op: &OperationDefinition) -> String {
    let method = if source.kind == SourceKind::Graphql { "GRAPHQL".to_owned() } else { op.verb() };
    let marker = if operation_writes(source, op) { "WRITE" } else { "READ" };
    let about = [op.description.trim(), source.description.as_deref().unwrap_or_default().trim()];
    let about: Vec<&str> = about.into_iter().filter(|t| !t.is_empty()).collect();
    let text = format!("{} — {} [{method} · {marker}]. {}", source.display_name(), op.name, about.join(" "));
    text.trim().to_owned()
}

fn input_schema(op: &OperationDefinition) -> Value {
    let mut properties = Object::new();
    let mut required = Vec::new();
    for param in &op.params {
        let mut schema = json!({ "type": param.kind.as_str() });
        if !param.description.is_empty() {
            schema["description"] = param.description.clone().into();
        }
        if param.required && param.default.is_null() {
            required.push(param.name.clone());
        } else {
            schema["default"] = param.default.clone();
        }
        properties.insert(param.name.clone(), schema);
    }
    let mut schema = json!({ "type": "object", "properties": properties });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

fn answer(value: Value) -> ToolAnswer {
    let Some((mime_type, data)) = binary_record(&value) else { return ToolAnswer::Json(value) };
    let (mime_type, data_base64) = (mime_type.to_owned(), data.to_owned());
    let mut metadata = value;
    if let Some(fields) = metadata.as_object_mut() {
        fields.shift_remove("data_base64");
    }
    if mime_type.starts_with("image/") {
        return ToolAnswer::Image { metadata, mime_type, data_base64 };
    }
    metadata["note"] = "binary content is not returned to an MCP caller; read it from a workflow data_source step \
                        (data_base64 field) instead"
        .into();
    ToolAnswer::Json(metadata)
}

impl AgentTools {
    /// `approvals`: `None` = switched off.
    pub fn new(
        sources: Arc<dyn Repository<DataSourceDefinition>>,
        executor: Executor,
        approvals: Option<Arc<dyn Approvals>>,
        runs: Arc<dyn RunStore>,
    ) -> Self {
        Self { sources, executor, approvals, runs }
    }

    /// Every tool by name. A grant leaves only what it covers; without one the
    /// caller is carrier itself.
    async fn tools(
        &self,
        grant: Option<&DatasourceGrant>,
    ) -> Result<BTreeMap<String, (Arc<DataSourceDefinition>, String)>> {
        let sources = match grant {
            None => self.sources.list().await?,
            Some(grant) => {
                let mut granted = Vec::new();
                for id in grant.grants.keys() {
                    granted.extend(self.sources.get(id).await?);
                }
                granted
            }
        };
        let mut tools = BTreeMap::new();
        for source in sources.into_iter().map(Arc::new) {
            for op in &source.operations {
                if grant.is_some_and(|grant| !grant.allows(&source.id, &op.name)) {
                    continue;
                }
                let origin = format!("{}.{}", source.id, op.name);
                if rewritable(&source, op) {
                    tracing::warn!(
                        operation = origin,
                        "not offered as a tool: its GraphQL query contains {{params.*}}, so a caller could rewrite it. \
                         Move those placeholders into `variables`."
                    );
                    continue;
                }
                match tools.entry(tool_name(&source.id, &op.name)) {
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert((Arc::clone(&source), op.name.clone()));
                    }
                    std::collections::btree_map::Entry::Occupied(entry) => tracing::error!(
                        operation = origin,
                        tool = entry.key(),
                        "not offered as a tool: another operation has the same tool name. Rename one of them."
                    ),
                }
            }
        }
        Ok(tools)
    }

    /// `tools/list`.
    pub async fn list(&self, grant: Option<&DatasourceGrant>) -> Result<Vec<ToolSpec>> {
        let tools = self.tools(grant).await?;
        let spec = |(name, (source, operation)): (String, (Arc<DataSourceDefinition>, String))| {
            let op = source.operation(&operation)?;
            Some(ToolSpec { name, description: description(&source, op), input_schema: input_schema(op) })
        };
        Ok(tools.into_iter().filter_map(spec).collect())
    }

    /// `tools/call`. An agent may guess the name of a tool it was not shown,
    /// so the grant is checked here again. A failed operation is an answer;
    /// `Err` is a call that was refused as such.
    pub async fn call(&self, grant: Option<&DatasourceGrant>, tool: &str, arguments: Object) -> Result<ToolAnswer> {
        let Some((source, operation)) = self.tools(grant).await?.remove(tool) else {
            if let Some(DatasourceGrant { envelope, .. }) = grant {
                tracing::warn!(
                    run = envelope.run_id,
                    agent = envelope.agent_id,
                    tool,
                    "ungranted data source tool refused"
                );
                return Err(Error::Forbidden(format!("Operation not granted: {tool}")));
            }
            return Err(Error::NotFound(format!("Unknown tool: {tool}")));
        };
        let done = self.run(grant, &source, &operation, arguments).await;
        Ok(done.unwrap_or_else(|error| {
            tracing::warn!(source = source.id, operation, %error, "data source tool failed");
            ToolAnswer::Json(json!({ "error": error.to_string() }))
        }))
    }

    async fn run(
        &self,
        grant: Option<&DatasourceGrant>,
        source: &Arc<DataSourceDefinition>,
        operation: &str,
        arguments: Object,
    ) -> Result<ToolAnswer> {
        if let Some(refusal) = self.hold(grant, source, operation, &arguments).await? {
            return Ok(ToolAnswer::Json(refusal));
        }
        let run_id = grant.map(|grant| grant.envelope.run_id.as_str()).filter(|id| !id.is_empty());
        let run = match run_id {
            Some(id) => self.runs.get(id).await?,
            None => None,
        };
        let executor = self.executor.for_workflow(run.as_ref().map_or("", |run| &run.graph_id));
        let reference = match executor.execute(source, operation, arguments, None).await? {
            Output::Value(value) => return Ok(answer(value)),
            Output::Stream(reference) => reference,
        };
        if !reference.truncated && reference.bytes <= BINARY_BYTES {
            let small = reference.bytes <= INLINE_BYTES;
            // Only a single document can be a picture.
            if small || reference.shape == carrier_core::model::DataShape::Value {
                let value = self.executor.load(&reference, Some(BINARY_BYTES)).await?;
                if small || binary_record(&value).is_some() {
                    return Ok(answer(value));
                }
            }
        }
        Ok(ToolAnswer::Json(json!({
            "too_large": true,
            "items": reference.items,
            "bytes": reference.bytes,
            "truncated": reference.truncated,
            "sample": reference.preview,
            "message": format!(
                "This operation returned {} records ({} bytes) — far more than can be returned here. Only a sample is \
                 included above. Narrow the request (add a filter, ask for fewer fields, or request a specific \
                 record), or run this operation from a workflow `data_source` step, where the full result can be \
                 folded over in chunks.",
                reference.items, reference.bytes
            ),
        })))
    }

    /// Hold a destructive call until somebody decides; the refusal, or `None`
    /// to go on.
    async fn hold(
        &self,
        grant: Option<&DatasourceGrant>,
        source: &Arc<DataSourceDefinition>,
        operation: &str,
        params: &Object,
    ) -> Result<Option<Value>> {
        let Some(approvals) = &self.approvals else { return Ok(None) };
        let Some(op) = source.operation(operation).filter(|op| is_destructive(source, op)) else { return Ok(None) };
        let plan = self.executor.preview(source, operation, params.clone()).await?;
        let rows = plan.affected_rows;
        if rows < 1 {
            return Ok(None);
        }
        let envelope = grant.map(|g| g.envelope.clone()).unwrap_or_default();
        // The workflow decides which history the decision is weighed against.
        let run = if envelope.run_id.is_empty() { None } else { self.runs.get(&envelope.run_id).await? };
        let request = ApprovalRequest {
            source_id: source.id.clone(),
            operation: operation.to_owned(),
            info: describe(source, op),
            params: params.clone(),
            plan,
            workflow_id: run.map(|run| run.graph_id).unwrap_or_default(),
            run_id: envelope.run_id,
            agent_id: envelope.agent_id,
        };
        let verdict = approvals.ask(request).await?;
        Ok((!verdict.approved).then(|| {
            json!({
                "error": format!(
                    "Refused: deleting {rows} row(s) via '{}.{operation}' was not approved ({}).",
                    source.id, verdict.status
                ),
                "approval_case_id": verdict.case_id,
                "approval_status": verdict.status,
                "reason": verdict.reason,
            })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_are_safe_and_stable() {
        assert_eq!(tool_name("crm", "list-all"), "ds_crm_list-all");
        assert_eq!(tool_name("my crm/v2", "a..b"), "ds_my_crm_v2_a_b");
        assert_eq!(tool_name("a_.b", "x"), "ds_a__b_x");
    }
}

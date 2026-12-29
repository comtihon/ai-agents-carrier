use carrier_core::model::Document;
use carrier_core::{json, Object, Value};
use carrier_expr::python_str;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseStatus {
    /// `deciding` is a claim whose owner died before writing the decision.
    #[default]
    #[serde(alias = "deciding")]
    Pending,
    Approved,
    Rejected,
    Expired,
    /// Vetoed, or the run is gone.
    Cancelled,
}

impl CaseStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Where a decision came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionSource {
    #[default]
    Ui,
    Slack,
    MetaLlm,
    Timeout,
    Api,
    /// A tool call to the management MCP server.
    Mcp,
}

impl DecisionSource {
    /// `approver_source` of a resume value; anything unknown came over the API.
    pub fn named(name: Option<&str>) -> Self {
        match name {
            None | Some("") => Self::Ui,
            Some(name) => Self::deserialize(json!(name)).unwrap_or(Self::Api),
        }
    }
}

/// What made the call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    /// A `data_source` step; its run is suspended.
    #[default]
    Workflow,
    /// An agent's tool call, which waits on an open request.
    Mcp,
    /// A person testing an operation in the editor.
    TryRun,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    #[default]
    Delete,
    Write,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Advice {
    Approve,
    Reject,
    #[default]
    Abstain,
}

/// What the meta-LLM said about a case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetaLlmVerdict {
    #[serde(default)]
    pub decision: Advice,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub model: String,
    /// The verdict was the decision; otherwise it is advice to a person.
    #[serde(default)]
    pub autonomous: bool,
    /// Decided cases it was formed from.
    #[serde(default)]
    pub history_size: usize,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
}

/// What a destructive call would do: the answer of `DataSources::preview`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ChangePlan {
    pub affected_rows: u64,
    pub targets: Vec<String>,
    pub sample: Vec<Value>,
    /// Which rows, without their contents.
    pub rows_label: String,
    pub change_kind: ChangeKind,
    pub details: Object,
}

/// One destructive data source call that waits for, or carries, a decision.
/// Kept afterwards: past decisions are what the meta-LLM goes by.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApprovalCase {
    #[serde(alias = "_id")]
    pub id: String,
    pub status: CaseStatus,
    pub workflow_id: String,
    pub workflow_name: String,
    pub run_id: String,
    pub step_id: Option<String>,
    pub agent_id: String,
    pub surface: Surface,
    pub datasource_id: String,
    pub datasource_name: String,
    pub operation: String,
    pub method: String,
    /// The first of `targets`.
    pub endpoint: String,
    pub targets: Vec<String>,
    pub params: Object,
    pub affected_rows: u64,
    /// Deleted rows, or before and after of written cells, each as text: the
    /// UI shows them as they are. Data values: only for surfaces that
    /// authenticate the reader.
    #[serde(deserialize_with = "texts")]
    pub affected_sample: Vec<String>,
    /// Which rows, without their contents.
    pub affected_rows_label: String,
    pub change_kind: ChangeKind,
    pub details: Object,
    /// Workflow, data source and operation: trust earned in one workflow does
    /// not carry over to another.
    pub history_key: String,
    pub meta_llm: Option<MetaLlmVerdict>,
    pub decision_source: Option<DecisionSource>,
    pub decided_by_name: String,
    pub decided_by_id: String,
    pub decided_at: Option<DateTime<Utc>>,
    pub reason: String,
    /// The meta-LLM approved alone: until then a person can cancel the call.
    pub veto_deadline: Option<DateTime<Utc>>,
    pub vetoed_by: String,
    /// The run is suspended until `veto_deadline`.
    pub held: bool,
    /// Users, by id or email, the step and its workflow name as approvers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub approvers: Vec<String>,
    pub slack_channel: String,
    pub slack_ts: String,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
}

/// Cases exist whose sample holds the rows themselves.
fn texts<'de, D: Deserializer<'de>>(sample: D) -> Result<Vec<String>, D::Error> {
    Ok(as_texts(&Vec::deserialize(sample)?))
}

pub(super) fn as_texts(sample: &[Value]) -> Vec<String> {
    sample.iter().map(python_str).collect()
}

impl Document for ApprovalCase {
    const COLLECTION: &'static str = "approvals";
    const KIND: &'static str = "approval case";

    fn id(&self) -> &str {
        &self.id
    }
}

/// The bucket decisions are counted in.
pub fn history_key(workflow_id: &str, source: &str, operation: &str) -> String {
    let workflow = if workflow_id.is_empty() { "-" } else { workflow_id };
    format!("{workflow}|{source}|{operation}")
}

impl ApprovalCase {
    /// Decided, and no longer open to a veto.
    pub fn is_settled(&self, now: DateTime<Utc>) -> bool {
        self.status != CaseStatus::Pending && !self.is_vetoable(now)
    }

    /// The meta-LLM approved it and a person may still stop it.
    pub fn is_vetoable(&self, now: DateTime<Utc>) -> bool {
        self.status == CaseStatus::Approved && self.veto_deadline.is_some_and(|deadline| now < deadline)
    }

    /// Closed because its run ended, not by anyone's decision.
    pub fn is_abandoned(&self) -> bool {
        self.status == CaseStatus::Cancelled && self.vetoed_by.is_empty()
    }

    /// The data source by the name people know.
    pub fn source_label(&self) -> &str {
        if self.datasource_name.is_empty() {
            &self.datasource_id
        } else {
            &self.datasource_name
        }
    }

    /// "12 rows", or "1 cell" for a spreadsheet write.
    pub fn count(&self) -> String {
        let unit = if self.change_kind == ChangeKind::Write { "cell" } else { "row" };
        format!("{} {unit}{}", self.affected_rows, if self.affected_rows == 1 { "" } else { "s" })
    }

    /// The operation and how much it affects, on one line.
    pub fn summary_line(&self) -> String {
        let rows = if self.affected_rows == 1 { "1 row".into() } else { format!("{} rows", self.affected_rows) };
        format!("{}.{} [{}] — {rows}", self.source_label(), self.operation, self.method)
    }

    /// The case as the API shows it. `summary` leaves out the fields that can
    /// be megabytes; dropped rather than empty, so a client can tell.
    pub fn to_response(&self, summary: bool) -> Value {
        let mut response = json!(self);
        if let Value::Object(fields) = &mut response {
            fields.insert("summary".into(), self.summary_line().into());
            fields.shift_remove("held");
            if summary {
                for bulky in ["params", "targets", "affected_sample", "details"] {
                    fields.shift_remove(bulky);
                }
            }
        }
        response
    }

    /// `interrupt_payload` of the suspended run.
    pub fn interrupt_payload(&self) -> Object {
        let payload = json!({
            "type": "datasource_approval",
            "case_id": self.id,
            "datasource_id": self.datasource_id,
            "datasource_name": self.datasource_name,
            "operation": self.operation,
            "method": self.method,
            "endpoint": self.endpoint,
            "affected_rows": self.affected_rows,
            "affected_sample": self.affected_sample,
            "targets": self.targets,
            "params": self.params,
            "meta_llm": self.meta_llm,
        });
        payload.as_object().cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sample_is_shown_as_texts_whichever_way_it_was_stored() {
        for stored in [json!(["{'id': '1', 'n': None}", "7"]), json!([{"id": "1", "n": null}, 7])] {
            let case: ApprovalCase = serde_json::from_value(json!({"id": "c", "affected_sample": stored})).unwrap();
            let expected = json!(["{'id': '1', 'n': None}", "7"]);
            assert_eq!(case.to_response(false)["affected_sample"], expected);
            assert_eq!(case.interrupt_payload()["affected_sample"], expected);
        }
    }
}

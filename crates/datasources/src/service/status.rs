use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::model::{Author, BindingKind, BindingTier, OutputShape, SheetBinding};

/// The stored test of generated code.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GoldenStatus {
    pub rows: usize,
    pub input_hash: String,
    pub output_hash: String,
    pub verified_at: Option<DateTime<Utc>>,
    pub verified_days_ago: Option<f64>,
}

/// State of the code of a tier-2 binding.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CodeStatus {
    pub script_id: String,
    pub content_hash: String,
    pub signature_version: i64,
    pub output_shape: OutputShape,
    pub rationale: String,
    pub activated: bool,
    pub stale: bool,
    pub stale_reason: String,
    pub golden: Option<GoldenStatus>,
}

/// Whether a binding holds generated code, and in what state it is.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ComputeStatus {
    pub name: String,
    pub operation: BindingKind,
    /// Read off the binding itself, not off what somebody set.
    pub tier: BindingTier,
    pub generated: bool,
    pub instruction: Option<String>,
    pub answers: BTreeMap<String, String>,
    pub authored_by: Author,
    pub model_id: Option<String>,
    pub edited_by_human: bool,
    pub compiled_at: Option<DateTime<Utc>>,
    pub schema_fingerprint: String,
    #[serde(flatten)]
    pub code: Option<CodeStatus>,
}

impl ComputeStatus {
    pub fn of(binding: &SheetBinding) -> Self {
        let resolution = &binding.resolution;
        let days = |at: DateTime<Utc>| ((Utc::now() - at).num_seconds() as f64 / 864.0).round() / 100.0;
        let golden = resolution.golden.as_ref().map(|golden| GoldenStatus {
            rows: golden.input_rows.len(),
            input_hash: golden.input_hash.clone(),
            output_hash: golden.output_hash.clone(),
            verified_at: golden.verified_at,
            verified_days_ago: golden.verified_at.map(days),
        });
        let code = binding.compute.as_ref().map(|compute| CodeStatus {
            script_id: compute.script_id.clone(),
            content_hash: compute.content_hash.clone(),
            signature_version: compute.signature_version,
            output_shape: compute.output_shape,
            rationale: compute.rationale.clone(),
            activated: compute.activated,
            stale: compute.stale,
            stale_reason: compute.stale_reason.clone(),
            golden,
        });
        Self {
            name: binding.name.clone(),
            operation: binding.operation,
            tier: if code.is_some() { BindingTier::Script } else { BindingTier::Binding },
            generated: code.is_some(),
            instruction: resolution.instruction.clone(),
            answers: resolution.answers.clone(),
            authored_by: resolution.authored_by,
            model_id: resolution.model_id.clone(),
            edited_by_human: resolution.edited_by_human,
            compiled_at: resolution.compiled_at,
            schema_fingerprint: binding.schema.fingerprint.clone(),
            code,
        }
    }
}

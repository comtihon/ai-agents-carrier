//! Generated transforms of sheet bindings.
//!
//! A model writes the computation and nothing else. The document, the tab and
//! the writable columns stay declared by the binding, so generated code
//! produces values and never addresses. Every path that runs it goes through
//! the same checks, whoever wrote it.

mod generate;
mod output;
mod prompt;
mod source;

use std::time::Duration;

use carrier_core::ports::{ScriptRequest, ScriptRunner};
use carrier_core::{json, Error, Object, Result, Value};

pub use self::generate::Question;
pub(crate) use self::generate::{generate, Outcome};
pub(crate) use self::output::{canonical, check_read, check_write, compare_golden, hash};
use self::source::validate;
pub(crate) use self::source::SIGNATURE;
use crate::model::{BindingKind, ComputeSpec, SheetBinding, SIGNATURE_VERSION};
use crate::sheets::{project, to_records};
use crate::text::sha256_hex;

/// What the deployment allows generated code to do.
#[derive(Debug, Clone)]
pub struct ComputePolicy {
    pub enabled: bool,
    /// Writes are off by default: a wrong read is wrong in its answer, a wrong
    /// write is wrong in somebody's spreadsheet.
    pub writes_enabled: bool,
    pub max_attempts: u32,
    /// Per run. Short: a transform either finishes at once or loops.
    pub timeout: Duration,
    /// LLM provider that writes transforms; `None` = the default one.
    pub provider: Option<String>,
    pub model: String,
}

impl Default for ComputePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            writes_enabled: false,
            max_attempts: 3,
            timeout: Duration::from_secs(10),
            provider: None,
            model: String::new(),
        }
    }
}

/// `sha256:…` of the stored source; logged per run, so an old value can be
/// traced to the code that computed it.
pub(crate) fn content_hash(code: &str) -> String {
    format!("sha256:{}", sha256_hex(code.as_bytes()))
}

/// `sheets_tx_<8 hex>`: the same code keeps its id.
pub(crate) fn script_id(code: &str) -> String {
    format!("sheets_tx_{}", &sha256_hex(code.as_bytes())[..8])
}

/// Identity of a compile request, made of what makes older code wrong.
pub(crate) fn cache_key(
    instruction: &str,
    answers: &std::collections::BTreeMap<String, String>,
    fingerprint: &str,
    model: &str,
) -> String {
    hash(&json!({
        "instruction": instruction.trim(),
        "answers": answers,
        "schema_fingerprint": fingerprint,
        "model_id": model,
        "signature_version": SIGNATURE_VERSION,
    }))
}

/// Rows of a fixture as the transform of `binding` sees them.
pub(crate) fn fixture_records(binding: &SheetBinding, rows: &[Vec<Value>]) -> Vec<Object> {
    let records = to_records(rows, &binding.schema.headers);
    match &binding.read {
        Some(read) => project(records, &read.columns),
        None => records,
    }
}

/// Runs transforms in the script sandbox.
pub(crate) struct Runner<'a> {
    scripts: &'a dyn ScriptRunner,
    policy: &'a ComputePolicy,
}

impl<'a> Runner<'a> {
    pub fn new(scripts: &'a dyn ScriptRunner, policy: &'a ComputePolicy) -> Self {
        Self { scripts, policy }
    }

    async fn run(&self, code: &str, records: &[Object], params: &Object) -> Result<Value> {
        let state = json!({ "records": records, "params": params });
        let request = ScriptRequest {
            // The call is fixed text; the model writes only what is called.
            code: format!("{}\n\noutput = transform(state[\"records\"], state[\"params\"])\n", code.trim_end()),
            globals: Object::from_iter([("state".to_owned(), state)]),
            records: None,
            timeout: self.policy.timeout,
            runtime: None,
            image: None,
            workspace: None,
            run_id: String::new(),
            step_id: String::new(),
        };
        self.scripts.run(request).await.map_err(|error| match error {
            // The sandbox is down: that says nothing about the code.
            Error::Unavailable(_) => error,
            error => Error::Invalid(format!("the transform did not produce a result: {error}")),
        })
    }

    /// Every check there is, in one place: compiling, a hand edit and a re-test
    /// cannot differ in strictness. `Invalid` = the code was refused.
    pub async fn verify(
        &self,
        code: &str,
        binding: &SheetBinding,
        records: &[Object],
        params: &Object,
    ) -> Result<Value> {
        validate(code)?;
        let output = self.run(code, records, params).await?;
        // Catches random numbers, the clock and the order of a set.
        if canonical(&output) != canonical(&self.run(code, records, params).await?) {
            return Err(Error::Invalid(
                "the transform is not deterministic: two runs over the same rows returned different results. A binding \
                 runs unattended, so its computation must not depend on the clock, on random, or on the iteration \
                 order of a set — sort before returning, and take any 'today' it needs from params rather than \
                 reading the clock."
                    .into(),
            ));
        }
        match &binding.write {
            Some(write) => {
                check_write(output.clone(), write.columns.keys())?;
            }
            None => check_read(&output, binding.compute.as_ref().map(|c| c.output_shape).unwrap_or_default())?,
        }
        Ok(output)
    }

    /// Run the stored code over the stored rows and compare with the stored
    /// output: does it still compute what was approved?
    pub async fn verify_golden(&self, binding: &SheetBinding, params: &Object) -> Result<Value> {
        let (Some(compute), Some(golden)) = (&binding.compute, &binding.resolution.golden) else {
            return Err(Error::Invalid(format!(
                "binding '{}' has no golden fixture to re-run — recompile it so one is recorded",
                binding.name
            )));
        };
        let records = fixture_records(binding, &golden.input_rows);
        let output = self.verify(&compute.code, binding, &records, params).await?;
        compare_golden(&golden.output, &output)?;
        Ok(output)
    }

    /// Run the transform of a binding in use.
    pub async fn run_stored(
        &self,
        binding: &SheetBinding,
        compute: &ComputeSpec,
        records: &[Object],
        params: &Object,
    ) -> Result<Value> {
        let refused = |why: String| Err(Error::Invalid(why));
        let name = &binding.name;
        if !compute.activated {
            return refused(format!(
                "binding '{name}' holds generated code that has not been activated. Open it, review the code and its \
                 output on your own sample rows, and confirm it — generated code never starts running just because it \
                 compiled."
            ));
        }
        if compute.stale {
            let why =
                if compute.stale_reason.is_empty() { String::new() } else { format!(" ({})", compute.stale_reason) };
            return refused(format!(
                "binding '{name}' is marked stale{why}. Re-test it and confirm the result before it runs again."
            ));
        }
        if !self.policy.enabled {
            return refused("generated sheet transforms are disabled on this backend (SHEETS_COMPUTE_ENABLED)".into());
        }
        // Checked here as well as on saving: switching it off has to stop
        // bindings stored while it was on.
        if binding.operation == BindingKind::Write && !self.policy.writes_enabled {
            return refused(format!(
                "binding '{name}' is a generated-code WRITE, and those are disabled on this backend \
                 (SHEETS_COMPUTE_WRITES_ENABLED). The read side of tier 2 is unaffected."
            ));
        }
        // On every run, so a stricter check also stops code stored before it.
        validate(&compute.code).map_err(|error| {
            Error::Invalid(format!("binding '{name}' holds a transform that no longer passes validation: {error}"))
        })?;
        let output = self.run(&compute.code, records, params).await?;
        tracing::info!(
            binding = %name, script = %compute.script_id, hash = %compute.content_hash, rows_in = records.len(),
            output = output::summary(&output), "generated transform ran"
        );
        Ok(output)
    }
}

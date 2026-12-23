//! Generated code of sheet bindings: compile, read, edit, activate, re-test,
//! stop.
//!
//! Storing code needs `admin`, reading and stopping it does not. Compiling
//! never switches code on, and an edit by a person ends generation for good.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use carrier_core::model::{Caller, Permission};
use carrier_core::{Error, Object, Result, Value};

use super::status::ComputeStatus;
use super::{binding_of, DataSourceService};
use crate::compute::{
    cache_key, content_hash, fixture_records, generate, hash, script_id, Outcome, Question, Runner, SIGNATURE,
};
use crate::model::{Author, BindingKind, BindingTier, ComputeSpec, DataSourceDefinition, GoldenFixture, SheetBinding};
use crate::sheets::{self, SheetProbe};
use crate::text::py_repr;

const HEADERS_CHANGED: &str = "the sheet's header row changed since this binding was saved";

/// Body of the compile route.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CompileRequest {
    /// Untrusted text. `None` repeats the stored one.
    pub instruction: Option<String>,
    /// By question; added to the stored answers.
    pub answers: BTreeMap<String, String>,
    /// Ask the model although nothing changed.
    pub force: bool,
    /// Sample parameters to test with; not stored.
    pub params: Object,
}

/// Outcome of compiling. The route answers `Error` with 422 and the reply as
/// the detail.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CompileReply {
    /// Nothing was stored: the answers are to be sent with the next call.
    Needs {
        binding: String,
        needs: Vec<Question>,
        instruction: String,
        answers: BTreeMap<String, String>,
    },
    /// The stored code answers the same request and still passes its test.
    Cached {
        binding: String,
        compute: Box<ComputeStatus>,
        code: String,
        needs: Vec<Question>,
    },
    /// Stored, switched off.
    Ok {
        binding: String,
        compute: Box<ComputeStatus>,
        code: String,
        rationale: String,
        /// What it computes from the rows it was tested with.
        output: Value,
        attempts: u32,
        needs: Vec<Question>,
    },
    Error {
        binding: String,
        error: String,
        code: Option<String>,
        attempts: u32,
    },
}

/// Outcome of the other changes to generated code.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LifecycleReply {
    Ok {
        binding: String,
        compute: Box<ComputeStatus>,
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<Value>,
    },
    /// The re-test failed: the code was switched off.
    Stale { binding: String, error: String, compute: Box<ComputeStatus> },
}

/// Generated code for review.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CodeView {
    pub binding: String,
    pub code: String,
    pub signature: &'static str,
    pub compute: ComputeStatus,
    pub golden: Option<GoldenFixture>,
}

fn refuse<T>(message: String) -> Result<T> {
    Err(Error::Invalid(message))
}

fn require_author(caller: &Caller, what: &str) -> Result<()> {
    if caller.has(Permission::Admin) {
        return Ok(());
    }
    Err(Error::Forbidden(format!(
        "Storing {what} requires admin permission. A tier-2 sheet binding holds Python that a language model wrote \
         from an instruction, and which this backend then executes -- sandboxed, but still code that nobody has read \
         at the moment it is stored. Authoring one is therefore an administrator's action, not an ordinary definition \
         edit. A tier-1 binding (a form: no code) needs only WRITE, and running or previewing a binding an \
         administrator activated needs no special permission at all."
    )))
}

fn compute_of(binding: &mut SheetBinding) -> Result<&mut ComputeSpec> {
    let name = &binding.name;
    binding.compute.as_mut().ok_or_else(|| Error::Invalid(format!("Binding '{name}' carries no generated code.")))
}

fn stop(binding: &mut SheetBinding, reason: &str) {
    if let Some(compute) = &mut binding.compute {
        compute.stale = true;
        reason.clone_into(&mut compute.stale_reason);
        compute.activated = false;
    }
}

fn verified(binding: &mut SheetBinding, activate: bool) {
    if let Some(compute) = &mut binding.compute {
        compute.activated |= activate;
        compute.stale = false;
        compute.stale_reason.clear();
    }
    if let Some(golden) = &mut binding.resolution.golden {
        golden.verified_at = Some(Utc::now());
    }
}

fn headers_now(probe: &SheetProbe) -> String {
    let quoted: Vec<String> = probe.headers.iter().map(|h| py_repr(h)).collect();
    format!("Headers now: {}", quoted.join(", "))
}

fn drifted(binding: &SheetBinding, probe: &SheetProbe) -> bool {
    !binding.schema.fingerprint.is_empty() && binding.schema.fingerprint != probe.fingerprint
}

impl DataSourceService {
    fn runner(&self) -> Runner<'_> {
        Runner::new(self.parts.executor.scripts().as_ref(), self.parts.executor.compute_policy())
    }

    /// Whether generated writes may be authored; running one is checked again.
    fn check_write_allowed(&self, binding: &SheetBinding) -> Result<()> {
        if binding.operation == BindingKind::Read || self.parts.executor.compute_policy().writes_enabled {
            return Ok(());
        }
        refuse(
            "Generated-code WRITE bindings are disabled on this backend (SHEETS_COMPUTE_WRITES_ENABLED is off). A \
             generated read is wrong in its response; a generated write is wrong in somebody's spreadsheet, so writes \
             are opt-in per deployment. Compose this as a tier-2 read plus a tier-1 write binding, or ask an operator \
             to enable the flag."
                .into(),
        )
    }

    /// The source, and a copy of the binding to change.
    async fn to_change(&self, caller: &Caller, id: &str, name: &str) -> Result<(DataSourceDefinition, SheetBinding)> {
        let source = self.scoped.get(caller, id).await?;
        let Some(binding) = source.binding(name).cloned() else {
            return refuse(format!("Binding '{name}' not found on '{id}'."));
        };
        Ok((source, binding))
    }

    async fn probe_binding(&self, source: &DataSourceDefinition, binding: &SheetBinding) -> Result<SheetProbe> {
        self.parts.credentials.check_principal(&source.auth)?;
        let (document, row) = (&binding.document, binding.schema.header_row);
        let source = Arc::new(source.clone());
        let probed = sheets::probe(&self.parts.executor, &source, &document.file_id, Some(&document.sheet), row).await;
        probed.map_err(|e| Error::Invalid(format!("Could not probe that spreadsheet: {e}")))
    }

    /// `POST …/bindings/{name}/compile`: have a model write the computation.
    pub async fn compile(
        &self,
        caller: &Caller,
        id: &str,
        name: &str,
        request: CompileRequest,
    ) -> Result<CompileReply> {
        require_author(caller, "a generated sheet transform")?;
        let (source, mut binding) = self.to_change(caller, id, name).await?;
        let policy = self.parts.executor.compute_policy().clone();
        if !policy.enabled {
            return refuse("Generated sheet transforms are disabled on this backend (SHEETS_COMPUTE_ENABLED).".into());
        }
        self.check_write_allowed(&binding)?;
        if binding.resolution.edited_by_human {
            return refuse(format!(
                "Binding '{name}' has been edited by hand, so it is no longer regenerated — a recompile would \
                 overwrite that edit. Edit the code directly, or delete the binding and start again if you want the \
                 model to have another go."
            ));
        }
        let instruction = request.instruction.or(binding.resolution.instruction.clone()).unwrap_or_default();
        if instruction.trim().is_empty() {
            return refuse(
                "An instruction is required: it is what the transform is generated from, and what a recompile \
                 reproduces it from."
                    .into(),
            );
        }
        let mut answers = binding.resolution.answers.clone();
        answers.extend(request.answers);

        // The model must see the headers the sheet has now.
        let probe = self.probe_binding(&source, &binding).await?;
        if drifted(&binding, &probe) {
            if binding.operation == BindingKind::Write {
                stop(&mut binding, HEADERS_CHANGED);
                let message = format!(
                    "The header row of '{}' has changed since binding '{name}' was saved, and it is a write. It has \
                     been marked stale rather than regenerated: check the column mappings against the new headers, \
                     save the binding, then recompile. {}",
                    binding.document.sheet,
                    headers_now(&probe)
                );
                self.store_binding(caller, &source, binding).await?;
                return refuse(message);
            }
            binding.schema.headers.clone_from(&probe.headers);
            binding.schema.fingerprint.clone_from(&probe.fingerprint);
            binding.schema.probed_at = Some(Utc::now());
        }

        let key = cache_key(&instruction, &answers, &binding.schema.fingerprint, &policy.model);
        let reusable = binding.compute.as_ref().filter(|c| !request.force && !c.stale && c.cache_key == key);
        if let Some(code) = reusable.map(|c| c.code.clone()) {
            // The key proves that the request is the same, not that the code
            // still computes the same.
            if let Err(error) = self.runner().verify_golden(&binding, &request.params).await {
                return Err(self
                    .failed_test(caller, source, binding, "the golden fixture stopped reproducing", error)
                    .await?);
            }
            let compute = Box::new(ComputeStatus::of(&binding));
            return Ok(CompileReply::Cached { binding: name.to_owned(), compute, code, needs: Vec::new() });
        }

        let llm = self.parts.llms.get(policy.provider.as_deref())?;
        let runner = self.runner();
        let outcome =
            generate(&runner, llm.as_ref(), &binding, &instruction, &answers, &probe.sample_rows, &request.params);
        let generated = match outcome.await? {
            Outcome::Questions(needs) => {
                return Ok(CompileReply::Needs { binding: name.to_owned(), needs, instruction, answers });
            }
            Outcome::Failed { error, code, attempts } => {
                return Ok(CompileReply::Error { binding: name.to_owned(), error, code, attempts });
            }
            Outcome::Done(generated) => *generated,
        };
        let (code, rationale) = (generated.compute.code.clone(), generated.compute.rationale.clone());
        let output = generated.golden.output.clone();
        let resolution = &mut binding.resolution;
        resolution.tier = BindingTier::Script;
        resolution.authored_by = Author::Llm;
        resolution.instruction = Some(instruction);
        resolution.answers = answers;
        resolution.model_id = Some(policy.model).filter(|m| !m.is_empty());
        resolution.script_id = Some(generated.compute.script_id.clone());
        resolution.golden = Some(generated.golden);
        // Switched off, even when the code it replaces was on: approval of
        // that code says nothing about this one.
        binding.compute = Some(generated.compute);
        let stored = self.store_binding(caller, &source, binding).await?;
        tracing::info!(
            binding = name,
            source = id,
            attempts = generated.attempts,
            "sheet transform compiled, switched off"
        );
        Ok(CompileReply::Ok {
            binding: name.to_owned(),
            compute: Box::new(ComputeStatus::of(&stored)),
            code,
            rationale,
            output,
            attempts: generated.attempts,
            needs: Vec::new(),
        })
    }

    /// Mark a binding stale because its test failed, and return the error to
    /// report. An error that says nothing about the code changes nothing.
    async fn failed_test(
        &self,
        caller: &Caller,
        source: DataSourceDefinition,
        mut binding: SheetBinding,
        what: &str,
        error: Error,
    ) -> Result<Error> {
        if matches!(error, Error::Invalid(_)) {
            stop(&mut binding, &format!("{what}: {error}"));
            self.store_binding(caller, &source, binding).await?;
        }
        Ok(error)
    }

    /// `GET …/bindings/{name}/code`.
    pub async fn code(&self, caller: &Caller, id: &str, name: &str) -> Result<CodeView> {
        let source = self.scoped.get(caller, id).await?;
        let binding = binding_of(&source, name)?;
        let compute = binding.compute.as_ref().ok_or_else(|| {
            Error::NotFound(format!(
                "Binding '{name}' is a tier-1 binding — a form, with no code. That is the normal case and needs no \
                 review."
            ))
        })?;
        Ok(CodeView {
            binding: name.to_owned(),
            code: compute.code.clone(),
            signature: SIGNATURE,
            compute: ComputeStatus::of(binding),
            golden: binding.resolution.golden.clone(),
        })
    }

    /// `PUT …/bindings/{name}/code`: replace the code by hand. It has to pass
    /// what generated code has to pass.
    pub async fn edit_code(
        &self,
        caller: &Caller,
        id: &str,
        name: &str,
        code: &str,
        params: &Object,
    ) -> Result<LifecycleReply> {
        require_author(caller, "an edited sheet transform")?;
        let (source, mut binding) = self.to_change(caller, id, name).await?;
        if binding.compute.is_none() {
            return refuse(format!(
                "Binding '{name}' is a tier-1 binding (a form, no code) — there is no transform to edit. Compile one \
                 from an instruction first."
            ));
        }
        self.check_write_allowed(&binding)?;
        let Some(mut golden) = binding.resolution.golden.take().filter(|g| !g.input_rows.is_empty()) else {
            return refuse(format!(
                "Binding '{name}' has no golden fixture rows to verify an edit against — recompile it first."
            ));
        };
        let records = fixture_records(&binding, &golden.input_rows);
        let output = self.runner().verify(code, &binding, &records, params).await?;

        let compute = compute_of(&mut binding)?;
        code.clone_into(&mut compute.code);
        compute.script_id = script_id(code);
        compute.content_hash = content_hash(code);
        compute.activated = false;
        compute.stale = false;
        compute.stale_reason.clear();
        binding.resolution.script_id = Some(script_id(code));
        binding.resolution.edited_by_human = true;
        golden.output_hash = hash(&output);
        golden.output = output.clone();
        golden.verified_at = Some(Utc::now());
        binding.resolution.golden = Some(golden);
        let stored = self.store_binding(caller, &source, binding).await?;
        tracing::info!(binding = name, source = id, "sheet transform edited by hand, switched off");
        Ok(LifecycleReply::Ok {
            binding: name.to_owned(),
            compute: Box::new(ComputeStatus::of(&stored)),
            code: Some(code.to_owned()),
            output: Some(output),
        })
    }

    /// `POST …/bindings/{name}/activate`: switch the code on. It is tested
    /// again, because that can be long after it was compiled.
    pub async fn activate(&self, caller: &Caller, id: &str, name: &str) -> Result<LifecycleReply> {
        require_author(caller, "a generated sheet transform")?;
        let (source, mut binding) = self.to_change(caller, id, name).await?;
        compute_of(&mut binding)?;
        self.check_write_allowed(&binding)?;
        let output = match self.runner().verify_golden(&binding, &Object::new()).await {
            Ok(output) => output,
            Err(error) => {
                return Err(self
                    .failed_test(caller, source, binding, "verification failed at activation", error)
                    .await?);
            }
        };
        verified(&mut binding, true);
        let stored = self.store_binding(caller, &source, binding).await?;
        tracing::info!(binding = name, source = id, "sheet transform activated");
        Ok(Self::done(&stored, Some(output)))
    }

    /// `POST …/bindings/{name}/retest`: does the code still compute what was
    /// approved, and does the sheet still have the header row it was written
    /// for? If not, it is switched off.
    pub async fn retest(&self, caller: &Caller, id: &str, name: &str) -> Result<LifecycleReply> {
        let (source, mut binding) = self.to_change(caller, id, name).await?;
        compute_of(&mut binding)?;
        let probe = self.probe_binding(&source, &binding).await?;
        let (error, reason) = if drifted(&binding, &probe) {
            let error = format!(
                "The sheet's header row has changed, so every column this binding resolves is suspect. Nothing was \
                 read or written. {}",
                headers_now(&probe)
            );
            (error, HEADERS_CHANGED.to_owned())
        } else {
            match self.runner().verify_golden(&binding, &Object::new()).await {
                Ok(output) => {
                    verified(&mut binding, false);
                    let stored = self.store_binding(caller, &source, binding).await?;
                    return Ok(Self::done(&stored, Some(output)));
                }
                Err(Error::Invalid(why)) => {
                    let reason = format!("the golden fixture stopped reproducing: {why}");
                    (why, reason)
                }
                Err(error) => return Err(error),
            }
        };
        stop(&mut binding, &reason);
        let stored = self.store_binding(caller, &source, binding).await?;
        Ok(LifecycleReply::Stale { binding: name.to_owned(), error, compute: Box::new(ComputeStatus::of(&stored)) })
    }

    /// `POST …/bindings/{name}/stale`: switch the code off until somebody
    /// confirms it again.
    pub async fn mark_stale(&self, caller: &Caller, id: &str, name: &str, reason: &str) -> Result<LifecycleReply> {
        let (source, mut binding) = self.to_change(caller, id, name).await?;
        compute_of(&mut binding)?;
        stop(&mut binding, if reason.is_empty() { "marked stale manually" } else { reason });
        let stored = self.store_binding(caller, &source, binding).await?;
        tracing::info!(binding = name, source = id, reason, "sheet transform marked stale");
        Ok(Self::done(&stored, None))
    }

    fn done(stored: &SheetBinding, output: Option<Value>) -> LifecycleReply {
        let compute = Box::new(ComputeStatus::of(stored));
        LifecycleReply::Ok { binding: stored.name.clone(), compute, code: None, output }
    }
}

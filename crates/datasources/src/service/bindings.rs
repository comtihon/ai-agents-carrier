use std::sync::Arc;

use serde::{Deserialize, Serialize};

use carrier_auth::access::ScopeRequest;
use carrier_core::model::Caller;
use carrier_core::{Error, Object, Result, Value};

use super::status::ComputeStatus;
use super::{binding_of, DataSourceService};
use crate::model::{
    validate_bindings, validate_operations, BindingKind, BindingResolution, BlankPolicy, DataSourceDefinition,
    InputOption, SheetBinding, WriteMode,
};
use crate::sample::editor_sample;
use crate::sheets::{self, changes, header_fingerprint, library, params_from_state, set_bindings, Cell, PlanStatus};

/// A binding in the list of its source.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BindingView {
    #[serde(flatten)]
    pub binding: SheetBinding,
    /// Name of the operation it is called by.
    pub compiled_operation: String,
    pub compute_status: ComputeStatus,
}

/// Body of the preview route: workflow state as the author thinks of it, or
/// the parameters of the compiled operation.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PreviewInput {
    pub state: Object,
    /// Wins over `state` when not empty.
    pub params: Object,
}

/// What a binding would do. Nothing is written.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum BindingPreview {
    Read(ReadPreview),
    Write(Box<WritePreview>),
    Failed(FailedPreview),
}

#[derive(Debug, Clone, Serialize)]
pub struct ReadPreview {
    pub status: &'static str,
    pub error: Option<String>,
    pub binding: String,
    pub operation: BindingKind,
    pub params: Object,
    pub range: Option<String>,
    pub rows: usize,
    /// A sample; `rows` counts all of them.
    pub output: Value,
    /// Empty, like `cells`: a read changes nothing.
    pub changes: Vec<String>,
    pub cells: Vec<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WritePreview {
    /// `ready` or `skipped`.
    pub status: PlanStatus,
    pub error: Option<String>,
    pub binding: String,
    pub operation: BindingKind,
    pub params: Object,
    pub reason: Option<String>,
    pub mode: WriteMode,
    pub row_number: Option<u64>,
    pub range: Option<String>,
    pub value_input_option: InputOption,
    pub blank_policy: BlankPolicy,
    pub cells: Vec<Cell>,
    /// The same lines an approver will read.
    pub changes: Vec<String>,
    pub cells_total: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct FailedPreview {
    pub status: &'static str,
    pub error: String,
    pub binding: String,
    pub changes: Vec<String>,
    pub cells: Vec<Value>,
}

/// A binding as a caller sent it, with what callers cannot claim replaced.
///
/// Generated code and where it came from are kept from `stored` and otherwise
/// empty: only compiling and editing write them, behind their own checks. A
/// binding without a fingerprint would have no protection against a changed
/// header row, so one is filled in.
pub(super) fn adopt(mut binding: SheetBinding, stored: Option<&SheetBinding>) -> SheetBinding {
    match stored.filter(|s| s.compute.is_some()) {
        Some(stored) => {
            binding.compute.clone_from(&stored.compute);
            binding.resolution.clone_from(&stored.resolution);
        }
        None => {
            binding.compute = None;
            binding.resolution = BindingResolution::default();
        }
    }
    if binding.schema.fingerprint.is_empty() {
        binding.schema.fingerprint = header_fingerprint(&binding.schema.headers);
    }
    binding
}

fn parse(raw: &Value) -> Result<SheetBinding> {
    serde_path_to_error::deserialize(raw).map_err(|error| {
        let at = error.path().to_string();
        let at = if at == "." { "binding".to_owned() } else { format!("binding.{at}") };
        Error::Invalid(format!("{at}: {}", error.into_inner()))
    })
}

impl DataSourceService {
    /// Store what `change` makes of the bindings of a source, together with
    /// the operations they compile to.
    async fn edit_bindings(
        &self,
        caller: &Caller,
        id: &str,
        change: impl Fn(&DataSourceDefinition) -> Result<Vec<SheetBinding>> + Send + Sync,
    ) -> Result<DataSourceDefinition> {
        let compiled = |mut source: DataSourceDefinition| {
            let bindings = change(&source)?;
            validate_bindings(&bindings)?;
            set_bindings(&mut source, bindings);
            validate_operations(&source)?;
            Ok(source)
        };
        let saved = self
            .scoped
            .edit(caller, id, &ScopeRequest::default(), |source| std::future::ready(compiled(source)))
            .await?;
        self.changed().await;
        if let Some(shelf) = &self.parts.shelf {
            for script in library() {
                let id = script.id;
                if let Err(error) = shelf.put(script).await {
                    tracing::warn!(script = id, %error, "cannot add a sheet function to the script library");
                }
            }
        }
        Ok(saved)
    }

    /// `GET /datasources/{id}/bindings`.
    pub async fn bindings(&self, caller: &Caller, id: &str) -> Result<Vec<BindingView>> {
        let source = self.scoped.get(caller, id).await?;
        let view = |binding: SheetBinding| BindingView {
            compiled_operation: binding.name.clone(),
            compute_status: ComputeStatus::of(&binding),
            binding,
        };
        Ok(source.bindings.into_iter().map(view).collect())
    }

    /// `POST /datasources/{id}/bindings`.
    pub async fn create_binding(&self, caller: &Caller, id: &str, raw: &Value) -> Result<SheetBinding> {
        let sent = parse(raw)?;
        let name = &sent.name;
        let change = |source: &DataSourceDefinition| {
            if source.binding(name).is_some() {
                return Err(Error::Conflict(format!("Binding '{name}' already exists on '{id}'")));
            }
            Self::with_binding(source, name, sent.clone())
        };
        Ok(binding_of(&self.edit_bindings(caller, id, change).await?, name)?.clone())
    }

    /// `PUT /datasources/{id}/bindings/{name}`. Another name in the body
    /// renames the binding and its operation.
    pub async fn update_binding(&self, caller: &Caller, id: &str, name: &str, raw: &Value) -> Result<SheetBinding> {
        let sent = parse(raw)?;
        let change = |source: &DataSourceDefinition| {
            binding_of(source, name)?;
            if sent.name != name && source.binding(&sent.name).is_some() {
                return Err(Error::Conflict(format!("Binding '{}' already exists", sent.name)));
            }
            Self::with_binding(source, name, sent.clone())
        };
        Ok(binding_of(&self.edit_bindings(caller, id, change).await?, &sent.name)?.clone())
    }

    /// Create the binding or replace the one of its name.
    pub async fn put_binding(&self, caller: &Caller, id: &str, raw: &Value) -> Result<SheetBinding> {
        let sent = parse(raw)?;
        let change = |source: &DataSourceDefinition| Self::with_binding(source, &sent.name, sent.clone());
        Ok(binding_of(&self.edit_bindings(caller, id, change).await?, &sent.name)?.clone())
    }

    fn check_free(source: &DataSourceDefinition, name: &str) -> Result<()> {
        if source.operation(name).is_none() {
            return Ok(());
        }
        Err(Error::Conflict(format!(
            "'{name}' is already an operation of '{}' — a binding compiles to an operation, so the names cannot collide",
            source.id
        )))
    }

    /// The bindings of `source` with `sent` in the place of the one called
    /// `name`, or at the end when there is none.
    fn with_binding(source: &DataSourceDefinition, name: &str, sent: SheetBinding) -> Result<Vec<SheetBinding>> {
        let at = source.bindings.iter().position(|b| b.name == name);
        if at.is_none() || sent.name != name {
            Self::check_free(source, &sent.name)?;
        }
        let mut bindings = source.bindings.clone();
        match at {
            Some(at) => bindings[at] = adopt(sent, Some(&source.bindings[at])),
            None => bindings.push(adopt(sent, None)),
        }
        Ok(bindings)
    }

    /// Store `binding`, which was made from `read` over some time.
    /// [`Error::Conflict`] when somebody else changed that binding meanwhile;
    /// other changes of the source are kept.
    pub(super) async fn store_binding(
        &self,
        caller: &Caller,
        read: &DataSourceDefinition,
        binding: SheetBinding,
    ) -> Result<SheetBinding> {
        let (id, name) = (&read.id, &binding.name);
        // Every save of the source sets the time anew.
        let content = |source: &DataSourceDefinition| {
            source.binding(name).cloned().map(|mut binding| {
                binding.resolution.compiled_at = None;
                binding
            })
        };
        let change = |source: &DataSourceDefinition| {
            if content(source) != content(read) {
                return Err(Error::Conflict(format!(
                    "Binding '{name}' of '{id}' was changed by someone else at the same moment; load it again and \
                     repeat your change"
                )));
            }
            let swap = |b: &SheetBinding| if b.name == *name { binding.clone() } else { b.clone() };
            Ok(source.bindings.iter().map(swap).collect())
        };
        Ok(binding_of(&self.edit_bindings(caller, id, change).await?, name)?.clone())
    }

    /// `DELETE /datasources/{id}/bindings/{name}`, with its operation.
    pub async fn delete_binding(&self, caller: &Caller, id: &str, name: &str) -> Result<()> {
        let change = |source: &DataSourceDefinition| {
            binding_of(source, name)?;
            Ok(source.bindings.iter().filter(|b| b.name != name).cloned().collect())
        };
        self.edit_bindings(caller, id, change).await?;
        Ok(())
    }

    /// `POST /datasources/{id}/bindings/{name}/preview`. The sheet is read: the
    /// row and the values before a write come from it.
    pub async fn preview_binding(
        &self,
        caller: &Caller,
        id: &str,
        name: &str,
        input: PreviewInput,
    ) -> Result<BindingPreview> {
        let source = Arc::new(self.scoped.get(caller, id).await?);
        let binding = binding_of(&source, name)?;
        self.parts.credentials.check_principal(&source.auth)?;
        let params = if input.params.is_empty() { params_from_state(binding, &input.state) } else { input.params };
        let preview = match binding.operation {
            BindingKind::Read => self.preview_read(&source, binding, params).await,
            BindingKind::Write => self.preview_write(&source, binding, params).await,
        };
        Ok(preview.unwrap_or_else(|error| {
            BindingPreview::Failed(FailedPreview {
                status: "error",
                error: error.to_string(),
                binding: name.to_owned(),
                changes: Vec::new(),
                cells: Vec::new(),
            })
        }))
    }

    async fn preview_read(
        &self,
        source: &Arc<DataSourceDefinition>,
        binding: &SheetBinding,
        params: Object,
    ) -> Result<BindingPreview> {
        let result = sheets::read(&self.parts.executor, source, binding, params.clone()).await?;
        let rows = match &result {
            Value::Array(rows) => rows.len(),
            Value::Null => 0,
            _ => 1,
        };
        Ok(BindingPreview::Read(ReadPreview {
            status: "ok",
            error: None,
            binding: binding.name.clone(),
            operation: BindingKind::Read,
            params,
            range: None,
            rows,
            output: editor_sample(&result),
            changes: Vec::new(),
            cells: Vec::new(),
        }))
    }

    async fn preview_write(
        &self,
        source: &Arc<DataSourceDefinition>,
        binding: &SheetBinding,
        params: Object,
    ) -> Result<BindingPreview> {
        let plan = sheets::plan(&self.parts.executor, source, binding, params.clone()).await?;
        Ok(BindingPreview::Write(Box::new(WritePreview {
            status: plan.status,
            error: None,
            binding: binding.name.clone(),
            operation: BindingKind::Write,
            params,
            mode: plan.mode,
            row_number: plan.row_number,
            range: plan.range(),
            value_input_option: plan.value_input_option,
            blank_policy: plan.blank_policy,
            changes: changes(&plan.cells),
            cells_total: plan.cells_total,
            reason: plan.reason,
            cells: plan.cells,
        })))
    }
}

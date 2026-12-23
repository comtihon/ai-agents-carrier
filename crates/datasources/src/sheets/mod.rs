//! Sheet bindings: named reads from and writes to a spreadsheet, resolved in
//! the call that uses them.
//!
//! A binding runs on the raw Sheets operations of its own source, so its
//! requests carry that source's credential, retries and limits.

mod build;
mod compile;
mod google;
mod grid;
mod library;
mod probe;
mod read;
mod template;
mod write;

use std::sync::Arc;

use carrier_core::{json, Error, Object, Result, Value};

pub use self::build::{Action, Cell};
pub(crate) use self::compile::{params_from_state, set_bindings};
pub use self::google::{FileStatus, GoogleFiles, ResolvedFile};
pub use self::grid::header_fingerprint;
pub(crate) use self::grid::{project, to_records};
pub use self::library::{library, LibraryScript};
pub(crate) use self::probe::probe;
pub use self::probe::{NamedRange, SheetProbe, SheetTab};
pub(crate) use self::read::read;
pub use self::template::{google_sheets_operations, google_sheets_template};
pub use self::write::PlanStatus;
pub(crate) use self::write::{changes, destructive_plan, plan};

use self::grid::{headers_of, Grid};
use crate::compute::Runner;
use crate::executor::Executor;
use crate::model::{BindingKind, DataSourceDefinition, SheetBinding};

/// A binding with what it needs to run.
struct Session<'a> {
    executor: &'a Executor,
    source: &'a Arc<DataSourceDefinition>,
    binding: &'a SheetBinding,
    /// Input values by state path.
    inputs: Object,
    /// The caller's values as given, which a generated transform receives.
    params: Object,
}

/// A table read from a sheet, header row first.
struct Table {
    grid: Grid,
    headers: Vec<String>,
    /// The range Sheets says it returned.
    range: Option<String>,
}

/// Call one raw Sheets operation of `source`.
async fn call(
    executor: &Executor,
    source: &Arc<DataSourceDefinition>,
    operation: &str,
    params: Value,
) -> Result<Value> {
    if source.operation(operation).is_none() {
        return Err(Error::Invalid(format!(
            "data source '{}' has no '{operation}' operation — a binding needs the Google Sheets operations on the same \
             source",
            source.id
        )));
    }
    let Value::Object(params) = params else {
        return Err(Error::Internal("sheet operation parameters are not an object".into()));
    };
    executor.execute_value(source, operation, params, None, source.byte_limit()).await
}

fn cells_of(payload: &Value) -> Result<Grid> {
    let Some(values) = payload.get("values").filter(|v| !v.is_null()) else { return Ok(Vec::new()) };
    serde_json::from_value(values.clone())
        .map_err(|_| Error::Upstream("Google Sheets answered with values that are not rows of cells".into()))
}

impl<'a> Session<'a> {
    fn new(
        executor: &'a Executor,
        source: &'a Arc<DataSourceDefinition>,
        binding: &'a SheetBinding,
        params: Object,
    ) -> Result<Self> {
        let mut inputs = Object::new();
        let mut missing = Vec::new();
        for (name, path) in compile::inputs(binding) {
            // The path itself is accepted too, for a caller that has values by path.
            match params.get(&name).or_else(|| params.get(&path)) {
                Some(value) => {
                    inputs.insert(path, value.clone());
                }
                None => missing.push(format!("{name} (= {path})")),
            }
        }
        if !missing.is_empty() {
            return Err(Error::Invalid(format!(
                "binding '{}' needs value(s) for {}",
                binding.name,
                missing.join(", ")
            )));
        }
        Ok(Self { executor, source, binding, inputs, params })
    }

    async fn call(&self, operation: &str, params: Value) -> Result<Value> {
        call(self.executor, self.source, operation, params).await
    }

    async fn table(&self, range: &str) -> Result<Table> {
        let read = self.binding.read.as_ref();
        let payload = self
            .call(
                "get_values",
                json!({
                    "spreadsheet_id": self.binding.document.file_id,
                    "range": range,
                    // A write compares its key with what a read would return.
                    "value_render_option": read.map(|r| r.value_render).unwrap_or_default(),
                    "date_time_render_option": read.map(|r| r.date_render).unwrap_or_default(),
                }),
            )
            .await?;
        if !payload.is_object() {
            return Err(Error::Upstream(format!("unexpected response reading {range}")));
        }
        let grid = cells_of(&payload)?;
        let range = payload.get("range").and_then(Value::as_str).filter(|r| !r.is_empty()).map(str::to_owned);
        Ok(Table { headers: headers_of(&grid), grid, range })
    }

    fn transform(&self) -> Runner<'_> {
        Runner::new(self.executor.scripts().as_ref(), self.executor.compute_policy())
    }
}

/// Run a binding.
pub(crate) async fn run(
    executor: &Executor,
    source: &Arc<DataSourceDefinition>,
    binding: &SheetBinding,
    params: Object,
) -> Result<Value> {
    match binding.operation {
        BindingKind::Read => read(executor, source, binding, params).await,
        BindingKind::Write => write::write(executor, source, binding, params).await,
    }
}

#[cfg(test)]
mod tests;

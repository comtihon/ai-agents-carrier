use std::sync::Arc;

use serde::Serialize;

use carrier_core::{json, Error, Object, Result, Value};

use super::build::{build, Action, Built, Cell, Payload};
use super::compile::table_range;
use super::grid::{check_fingerprint, find_row, to_records};
use super::{cells_of, Session, Table};
use crate::compute::check_write;
use crate::executor::Executor;
use crate::model::{
    BlankPolicy, ComputeSpec, DataSourceDefinition, InputOption, OnMissingWrite, SheetBinding, WriteMode, WriteSpec,
    COMPUTE_PATH_PREFIX,
};
use crate::risk::{ChangeKind, DestructivePlan};
use crate::text::describe;

/// Cells listed in a preview or an approval.
const SHOWN_CELLS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Ready,
    Skipped,
}

/// A write that was worked out completely and not made.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct WritePlan {
    pub status: PlanStatus,
    pub reason: Option<String>,
    pub mode: WriteMode,
    pub row_number: Option<u64>,
    /// The first 50.
    pub cells: Vec<Cell>,
    pub cells_total: usize,
    pub value_input_option: InputOption,
    pub blank_policy: BlankPolicy,
    /// Cells that will change, of all of them.
    #[serde(skip)]
    pub writes: usize,
    #[serde(skip)]
    request: Option<(&'static str, Value)>,
}

impl WritePlan {
    /// The A1 ranges it would write; an append has none before it is made.
    pub fn range(&self) -> Option<String> {
        let entries = self.request.as_ref()?.1.get("data")?.as_array()?;
        let ranges: Vec<&str> = entries.iter().filter_map(|e| e.get("range")?.as_str()).collect();
        (!ranges.is_empty()).then(|| ranges.join(", "))
    }
}

/// Work out a write: read the table, find the row, check the header row, build
/// the values. An approver is shown exactly this.
pub(crate) async fn plan(
    executor: &Executor,
    source: &Arc<DataSourceDefinition>,
    binding: &SheetBinding,
    params: Object,
) -> Result<WritePlan> {
    let Some(write) = &binding.write else {
        return Err(Error::Invalid(format!("binding '{}' is not a write binding", binding.name)));
    };
    let mut session = Session::new(executor, source, binding, params)?;
    if write.mode == WriteMode::SetCells {
        return session.plan_cells(write).await;
    }
    // The row comes from this very read: a number resolved earlier points at
    // another row as soon as somebody inserts one above it.
    let table = session.table(&table_range(binding)).await?;
    let mut mode = write.mode;
    let mut row = None;
    if mode == WriteMode::UpdateByKey {
        let column = write.key_column.as_deref().unwrap_or_default();
        let wanted = write.key_value.as_ref().map(|v| v.resolve(&session.inputs)).transpose()?.unwrap_or_default();
        row = find_row(&table.grid, column, &wanted, session.header_row())?;
        match write.on_missing {
            _ if row.is_some() => {}
            OnMissingWrite::Append => mode = WriteMode::AppendRow,
            OnMissingWrite::Error => {
                return Err(Error::Invalid(format!(
                    "no row in '{}' has {column} = {}, and this binding's on_missing is 'error'",
                    binding.document.sheet,
                    describe(&wanted)
                )));
            }
            OnMissingWrite::Skip => {
                let reason = format!("no row has {column} = {}; on_missing is 'skip'", describe(&wanted));
                return Ok(WritePlan::skipped(write, reason));
            }
        }
    }
    check_fingerprint(&table.headers, &binding.schema.fingerprint)?;
    let values = match &binding.compute {
        Some(compute) => session.computed(write, compute, &table).await?,
        None => session.columns(write)?,
    };
    let mut built = build(binding, write, mode, &values, row)?;
    if let Some(row) = row {
        session.add_before(&mut built.cells, &table, row);
    }
    Ok(session.ready(write, mode, row, built))
}

impl WritePlan {
    fn skipped(write: &WriteSpec, reason: String) -> Self {
        Self {
            status: PlanStatus::Skipped,
            reason: Some(reason),
            mode: write.mode,
            row_number: None,
            cells: Vec::new(),
            cells_total: 0,
            value_input_option: write.value_input_option,
            blank_policy: write.blank_policy,
            writes: 0,
            request: None,
        }
    }
}

impl Session<'_> {
    fn header_row(&self) -> u64 {
        u64::try_from(self.binding.schema.header_row).unwrap_or(1).max(1)
    }

    fn columns(&self, write: &WriteSpec) -> Result<Object> {
        write.columns.iter().map(|(name, value)| Ok((name.clone(), value.resolve(&self.inputs)?))).collect()
    }

    /// Values of a generated transform. A column it names itself wins over the
    /// declared value; one the binding does not declare fails the write.
    async fn computed(&mut self, write: &WriteSpec, compute: &ComputeSpec, table: &Table) -> Result<Object> {
        let records = to_records(table.grid.get(1..).unwrap_or_default(), &table.headers);
        let output = self.transform().run_stored(self.binding, compute, &records, &self.params).await?;
        let computed = check_write(output, write.columns.keys()).map_err(|e| {
            Error::Invalid(format!("binding '{}' produced values it may not write: {e}", self.binding.name))
        })?;
        for (field, value) in &computed {
            self.inputs.insert(format!("{COMPUTE_PATH_PREFIX}{field}"), value.clone());
        }
        let mut values = self.columns(write)?;
        values.extend(computed);
        Ok(values)
    }

    /// Current values from the table the row number came from.
    fn add_before(&self, cells: &mut [Cell], table: &Table, row: u64) {
        let row = usize::try_from(row - self.header_row()).ok().and_then(|at| table.grid.get(at));
        for cell in cells {
            let at = table.headers.iter().position(|h| Some(h) == cell.column.as_ref());
            if let Some(current) = at.and_then(|at| row?.get(at)) {
                cell.before = current.clone();
            }
            if cell.action == Action::Skip {
                cell.after = cell.before.clone();
            }
        }
    }

    async fn plan_cells(&self, write: &WriteSpec) -> Result<WritePlan> {
        let values: Object = write
            .cells
            .iter()
            .map(|cell| Ok((cell.range.render().to_owned(), cell.value.resolve(&self.inputs)?)))
            .collect::<Result<_>>()?;
        let mut built = build(self.binding, write, WriteMode::SetCells, &values, None)?;
        let ranges: Vec<&str> = built.cells.iter().map(|c| c.a1.as_str()).collect();
        if !ranges.is_empty() {
            let current = self
                .call(
                    "batch_get_values",
                    json!({
                        "spreadsheet_id": self.binding.document.file_id,
                        "ranges": ranges,
                        "value_render_option": "UNFORMATTED_VALUE",
                        "date_time_render_option": "FORMATTED_STRING",
                    }),
                )
                .await?;
            let answers = current.get("valueRanges").and_then(Value::as_array).into_iter().flatten();
            for (cell, answer) in built.cells.iter_mut().zip(answers) {
                if let Some(value) = cells_of(answer)?.into_iter().next().and_then(|row| row.into_iter().next()) {
                    cell.before = value;
                }
                if cell.action == Action::Skip {
                    cell.after = cell.before.clone();
                }
            }
        }
        Ok(self.ready(write, WriteMode::SetCells, None, built))
    }

    fn ready(&self, write: &WriteSpec, mode: WriteMode, row_number: Option<u64>, built: Built) -> WritePlan {
        let mut cells = built.cells;
        let cells_total = cells.len();
        let writes = cells.iter().filter(|c| c.action == Action::Write).count();
        cells.truncate(SHOWN_CELLS);
        let file = &self.binding.document.file_id;
        let option = write.value_input_option;
        let request = match built.payload {
            Payload::Append(row) => Some((
                "append_values",
                json!({
                    "spreadsheet_id": file, "range": table_range(self.binding), "values": [row],
                    "value_input_option": option,
                    // Sheets' own default overwrites whatever is below the table.
                    "insert_data_option": "INSERT_ROWS",
                }),
            )),
            Payload::Ranges(data) if data.is_empty() => None,
            Payload::Ranges(data) => Some((
                "batch_update_values",
                json!({"spreadsheet_id": file, "data": data, "value_input_option": option}),
            )),
        };
        WritePlan {
            status: PlanStatus::Ready,
            reason: None,
            mode,
            row_number,
            cells,
            cells_total,
            value_input_option: option,
            blank_policy: write.blank_policy,
            writes,
            request,
        }
    }
}

/// Work out the write and make it, in one go.
pub(super) async fn write(
    executor: &Executor,
    source: &Arc<DataSourceDefinition>,
    binding: &SheetBinding,
    params: Object,
) -> Result<Value> {
    let plan = plan(executor, source, binding, params).await?;
    if plan.status == PlanStatus::Skipped {
        return Ok(json!({"status": "skipped", "reason": plan.reason, "cells_written": 0}));
    }
    let Some((operation, params)) = plan.request else {
        return Ok(json!({
            "status": "no_change",
            "reason": "every named column resolved to a blank value and blank_policy is 'skip'",
            "cells_written": 0,
        }));
    };
    let response = super::call(executor, source, operation, params).await?;
    let written: Vec<Cell> = plan.cells.into_iter().filter(|c| c.action == Action::Write).collect();
    Ok(json!({
        "status": "ok",
        "mode": plan.mode,
        "row_number": plan.row_number,
        "cells_written": plan.writes,
        "cells": written,
        "response": response,
    }))
}

/// Planned cells as lines a person can judge.
pub(crate) fn changes(cells: &[Cell]) -> Vec<String> {
    let line = |cell: &Cell| {
        let column = cell.column.as_ref().map(|c| format!(" ({c})")).unwrap_or_default();
        let before = describe(&cell.before);
        match cell.action {
            Action::Skip => format!("{}{column}: left unchanged ({before})", cell.a1),
            Action::Write => format!("{}{column}: {before} → {}", cell.a1, describe(&cell.after)),
        }
    };
    cells.iter().map(line).collect()
}

/// The write as an approval sees it. No cell to write means nothing to
/// approve. `rows_label` says which row without its contents, so a chat
/// message can carry it; the values stay in `sample`.
pub(crate) async fn destructive_plan(
    executor: &Executor,
    source: &Arc<DataSourceDefinition>,
    binding: &SheetBinding,
    params: Object,
) -> Result<DestructivePlan> {
    let plan = plan(executor, source, binding, params).await?;
    let document = &binding.document;
    let name = if document.name.is_empty() { &document.file_id } else { &document.name };
    let place = format!("{name} · {}", document.sheet);
    let (rows_label, target) = match (plan.row_number, plan.mode) {
        (Some(row), _) => (format!("row {row}"), format!("{place} row {row}")),
        (None, WriteMode::AppendRow) => ("a new row".to_owned(), format!("{place} (new row)")),
        _ => (String::new(), place),
    };
    let skipped = plan.status == PlanStatus::Skipped;
    Ok(DestructivePlan {
        affected_rows: plan.writes as u64,
        targets: if skipped { Vec::new() } else { vec![target] },
        sample: changes(&plan.cells).into_iter().map(Value::String).collect(),
        change_kind: ChangeKind::Write,
        details: Object::new(),
        rows_label: if skipped { String::new() } else { rows_label },
    })
}

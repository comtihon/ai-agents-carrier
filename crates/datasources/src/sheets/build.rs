use serde::Serialize;

use carrier_core::{Error, Object, Result, Value};

use super::grid::{a1_range, column_letter};
use crate::model::{BlankPolicy, InputOption, SheetBinding, WriteMode, WriteSpec};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Write,
    /// Blank under `blank_policy: skip`: the cell stays as it is.
    Skip,
}

/// One planned cell, as previews and approvals show it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Cell {
    pub a1: String,
    pub column: Option<String>,
    pub value: Value,
    pub action: Action,
    pub before: Value,
    pub after: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct RangeWrite {
    pub range: String,
    pub values: Vec<Vec<Value>>,
}

/// What a write sends.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Payload {
    Ranges(Vec<RangeWrite>),
    Append(Vec<Value>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Built {
    pub payload: Payload,
    pub cells: Vec<Cell>,
}

fn blank() -> Value {
    Value::String(String::new())
}

/// The value as it may be stored.
///
/// Under `USER_ENTERED` a value starting like an expression would run as a
/// formula with the permissions of whoever opens the sheet, and what a binding
/// writes comes from tickets, mails and models. An apostrophe makes it text.
fn guard(write: &WriteSpec, value: Value) -> Value {
    if write.value_input_option == InputOption::Raw || write.allow_formulas {
        return value;
    }
    match value {
        Value::String(text) if text.starts_with(['=', '+', '-', '@']) => Value::String(format!("'{text}")),
        other => other,
    }
}

/// Value and action of one cell under the blank policy.
fn decide(write: &WriteSpec, value: Option<&Value>) -> (Value, Action) {
    let value = value.cloned().unwrap_or_default();
    if !(value.is_null() || value == "") {
        return (guard(write, value), Action::Write);
    }
    match write.blank_policy {
        BlankPolicy::Skip => (value, Action::Skip),
        BlankPolicy::Clear => (blank(), Action::Write),
    }
}

fn cell(a1: String, column: Option<&str>, value: Value, action: Action) -> Cell {
    Cell { a1, column: column.map(str::to_owned), after: value.clone(), value, action, before: blank() }
}

/// Compose a write from values by column (by range for `set_cells`). `row` is
/// the sheet row of an update. A column the binding does not name never
/// appears in the result.
pub(crate) fn build(
    binding: &SheetBinding,
    write: &WriteSpec,
    mode: WriteMode,
    values: &Object,
    row: Option<u64>,
) -> Result<Built> {
    if mode == WriteMode::SetCells {
        return Ok(set_cells(write, values));
    }
    let headers = &binding.schema.headers;
    let mut placed: Vec<(usize, &str, Value, Action)> = Vec::new();
    for name in write.columns.keys() {
        let at = headers
            .iter()
            .position(|h| h == name)
            .ok_or_else(|| Error::Invalid(format!("write names column '{name}', which the sheet does not have")))?;
        let (value, action) = decide(write, values.get(name));
        placed.push((at, name, value, action));
    }
    placed.sort_by_key(|(at, ..)| *at);
    let title = &binding.document.sheet;
    if mode == WriteMode::AppendRow {
        return append(title, placed);
    }
    let row = row.ok_or_else(|| {
        Error::Invalid(
            "no sheet row was resolved for this write — the row lookup has to run in the same execution as the write"
                .into(),
        )
    })?;
    Ok(update(title, placed, row))
}

/// Neighbouring columns share a range. A skipped one ends it: writing across
/// would overwrite the cell that is to stay.
fn update(title: &str, placed: Vec<(usize, &str, Value, Action)>, row: u64) -> Built {
    let mut runs: Vec<(usize, Vec<Value>)> = Vec::new();
    for (at, _, value, _) in placed.iter().filter(|(.., action)| *action == Action::Write) {
        match runs.last_mut() {
            Some((start, values)) if *start + values.len() == *at => values.push(value.clone()),
            _ => runs.push((*at, vec![value.clone()])),
        }
    }
    let reference = |at: usize| format!("{}{row}", column_letter(at));
    let ranges = runs.into_iter().map(|(start, values)| {
        let end = if values.len() > 1 { reference(start + values.len() - 1) } else { String::new() };
        RangeWrite { range: a1_range(title, &reference(start), &end), values: vec![values] }
    });
    Built {
        payload: Payload::Ranges(ranges.collect()),
        cells: placed
            .into_iter()
            .map(|(at, name, value, action)| cell(a1_range(title, &reference(at), ""), Some(name), value, action))
            .collect(),
    }
}

/// A new row has nothing to leave alone, so a skipped cell is an empty one.
fn append(title: &str, placed: Vec<(usize, &str, Value, Action)>) -> Result<Built> {
    let Some((last, ..)) = placed.last() else {
        return Err(Error::Invalid("this write names no columns, so there is nothing to append".into()));
    };
    let mut row = vec![blank(); last + 1];
    let mut cells = Vec::new();
    for (at, name, value, action) in placed {
        let value = if action == Action::Skip { blank() } else { value };
        row[at] = value.clone();
        cells.push(cell(
            a1_range(title, &format!("{}<new row>", column_letter(at)), ""),
            Some(name),
            value,
            Action::Write,
        ));
    }
    Ok(Built { payload: Payload::Append(row), cells })
}

fn set_cells(write: &WriteSpec, values: &Object) -> Built {
    let mut ranges = Vec::new();
    let mut cells = Vec::new();
    for entry in &write.cells {
        let range = entry.range.render();
        let (value, action) = decide(write, values.get(range));
        if action == Action::Write {
            ranges.push(RangeWrite { range: range.to_owned(), values: vec![vec![value.clone()]] });
        }
        cells.push(cell(range.to_owned(), None, value, action));
    }
    Built { payload: Payload::Ranges(ranges), cells }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn write(spec: Value, mode: WriteMode, values: Value, row: Option<u64>) -> Result<(Value, Vec<String>), String> {
        let binding: SheetBinding = serde_json::from_value(json!({
            "name": "w", "document": {"file_id": "f", "sheet": "My Tab"}, "operation": "write",
            "schema": {"headers": ["id", "status", "owner", "notes"]}, "write": spec,
        }))
        .unwrap();
        let spec = binding.write.clone().unwrap();
        let built = build(&binding, &spec, mode, values.as_object().unwrap(), row).map_err(|e| e.to_string())?;
        let payload = match built.payload {
            Payload::Ranges(ranges) => json!(ranges),
            Payload::Append(row) => json!(row),
        };
        let cells = built.cells.iter().map(|c| format!("{} {} {:?}", c.a1, c.value, c.action)).collect();
        Ok((payload, cells))
    }

    fn columns(names: &[&str]) -> Value {
        names.iter().map(|n| ((*n).to_owned(), json!({"from": format!("state.{n}")}))).collect::<Object>().into()
    }

    #[test]
    fn neighbours_share_a_range_and_a_skip_splits_it() {
        let spec = json!({"columns": columns(&["id", "status", "owner"])});
        let (payload, _) =
            write(spec.clone(), WriteMode::UpdateByKey, json!({"id": 1, "status": "x", "owner": "y"}), Some(7))
                .unwrap();
        assert_eq!(payload, json!([{"range": "'My Tab'!A7:C7", "values": [[1, "x", "y"]]}]));
        let (payload, cells) =
            write(spec, WriteMode::UpdateByKey, json!({"id": 1, "status": null, "owner": "y"}), Some(7)).unwrap();
        assert_eq!(
            payload,
            json!([{"range": "'My Tab'!A7", "values": [[1]]}, {"range": "'My Tab'!C7", "values": [["y"]]}])
        );
        assert_eq!(cells[1], "'My Tab'!B7 null Skip");
        let gap = json!({"columns": columns(&["id", "notes"]), "blank_policy": "clear"});
        let (payload, _) = write(gap, WriteMode::UpdateByKey, json!({"id": 1, "notes": ""}), Some(2)).unwrap();
        assert_eq!(
            payload,
            json!([{"range": "'My Tab'!A2", "values": [[1]]}, {"range": "'My Tab'!D2", "values": [[""]]}])
        );
    }

    #[test]
    fn an_append_places_values_at_their_columns() {
        let spec = json!({"columns": columns(&["status", "owner"])});
        let (payload, cells) = write(spec, WriteMode::AppendRow, json!({"owner": "y"}), None).unwrap();
        assert_eq!(payload, json!(["", "", "y"]));
        assert_eq!(cells, ["'My Tab'!B<new row> \"\" Write", "'My Tab'!C<new row> \"y\" Write"]);
    }

    #[test]
    fn a_write_does_not_guess() {
        let spec = json!({"columns": columns(&["status"])});
        assert!(write(spec, WriteMode::UpdateByKey, json!({"status": "x"}), None)
            .unwrap_err()
            .contains("no sheet row"));
        let gone = json!({"columns": columns(&["gone"])});
        assert!(write(gone, WriteMode::UpdateByKey, json!({}), Some(1)).unwrap_err().contains("'gone'"));
    }

    #[test]
    fn values_do_not_become_formulas() {
        let cell = |option: &str, allow: bool, value: Value| {
            let spec = json!({
                "columns": columns(&["status"]), "value_input_option": option, "allow_formulas": allow,
            });
            let (payload, _) = write(spec, WriteMode::UpdateByKey, json!({"status": value}), Some(1)).unwrap();
            payload[0]["values"][0][0].clone()
        };
        for lead in ["=IMPORTRANGE(1)", "+1", "-1", "@x"] {
            assert_eq!(cell("USER_ENTERED", false, json!(lead)), json!(format!("'{lead}")));
            assert_eq!(cell("USER_ENTERED", true, json!(lead)), json!(lead));
            assert_eq!(cell("RAW", false, json!(lead)), json!(lead));
        }
        assert_eq!(cell("USER_ENTERED", false, json!("a=b")), json!("a=b"));
        assert_eq!(cell("USER_ENTERED", false, json!(-5)), json!(-5));
    }

    #[test]
    fn set_cells_writes_only_the_named_ranges() {
        let spec = json!({"mode": "set_cells", "cells": [
            {"range": {"a1": "Sheet1!B2"}, "value": {"literal": 1}}, {"range": {"named_range": "total"}, "value": {"literal": ""}},
        ]});
        let (payload, cells) = write(spec, WriteMode::SetCells, json!({"Sheet1!B2": 1, "total": ""}), None).unwrap();
        assert_eq!(payload, json!([{"range": "Sheet1!B2", "values": [[1]]}]));
        assert_eq!(cells, ["Sheet1!B2 1 Write", "total \"\" Skip"]);
    }
}

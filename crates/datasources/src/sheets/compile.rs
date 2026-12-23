//! A binding as the operation everything else calls.

use std::collections::BTreeSet;

use chrono::Utc;

use carrier_core::{Object, Value};

use super::grid::a1_range;
use crate::model::{
    DataSourceDefinition, InputOption, OnMissingWrite, OperationDefinition, ParamSpec, ReadMode, ReadSpec, RetryPolicy,
    SheetBinding, WriteMode, WriteSpec,
};

/// Last column that is read; a probe shows the author the same range.
pub(crate) const LAST_COLUMN: &str = "Z";

/// `state.project.id` → `project_id`.
fn param_name(path: &str) -> String {
    let path = path.trim();
    let path = ["state.", "$.state.", "$."].into_iter().find_map(|prefix| path.strip_prefix(prefix)).unwrap_or(path);
    let words: Vec<String> = path
        .to_lowercase()
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect();
    let slug = words.join("_");
    match slug.chars().next() {
        None => "value".into(),
        Some(first) if first.is_ascii_digit() => format!("v_{slug}"),
        Some(_) => slug,
    }
}

/// Parameter name and state path of every input. Paths that flatten to the
/// same name are numbered.
pub(crate) fn inputs(binding: &SheetBinding) -> Vec<(String, String)> {
    let mut taken = BTreeSet::new();
    let mut unique = |name: String| {
        let mut candidate = name.clone();
        let mut number = 2;
        while !taken.insert(candidate.clone()) {
            candidate = format!("{name}_{number}");
            number += 1;
        }
        candidate
    };
    binding.state_paths().into_iter().map(|path| (unique(param_name(path)), path.to_owned())).collect()
}

/// Inputs taken from a snapshot of workflow state; a missing path is null.
pub(crate) fn params_from_state(binding: &SheetBinding, state: &Object) -> Object {
    let state = Value::Object(state.clone());
    let walk = |path: &str| {
        let path = path.strip_prefix("$.").unwrap_or(path);
        let parts = path.strip_prefix("state.").unwrap_or(path).split('.').filter(|part| !part.is_empty());
        let mut at = &state;
        for part in parts {
            at = match at {
                Value::Object(fields) => fields.get(part)?,
                Value::Array(items) => items.get(part.parse::<usize>().ok()?)?,
                _ => return None,
            };
        }
        Some(at.clone())
    };
    inputs(binding).into_iter().map(|(name, path)| (name, walk(&path).unwrap_or_default())).collect()
}

/// The table with its header row, in one read: the header check and the rows
/// have to come from the same snapshot.
pub(crate) fn table_range(binding: &SheetBinding) -> String {
    a1_range(&binding.document.sheet, &format!("A{}", binding.schema.header_row), LAST_COLUMN)
}

/// What a read binding reads.
pub(crate) fn read_range(binding: &SheetBinding, read: &ReadSpec) -> String {
    match (&read.range, read.mode) {
        (Some(range), ReadMode::Cells) => range.render().to_owned(),
        _ => table_range(binding),
    }
}

fn place(binding: &SheetBinding) -> String {
    let document = &binding.document;
    let name = if document.name.is_empty() { &document.file_id } else { &document.name };
    format!("tab '{}' of '{name}'", document.sheet)
}

fn describe_read(binding: &SheetBinding, read: &ReadSpec) -> String {
    let place = place(binding);
    let key = &binding.output.key;
    let tail = if key.is_empty() { String::new() } else { format!(" Result is published under '{key}'.") };
    let columns = format!("columns {}", read.columns.join(", "));
    if let Some(compute) = &binding.compute {
        // An agent that sees only this text has to learn that a model wrote
        // the computation.
        let what = if read.columns.is_empty() { "every column".to_owned() } else { columns };
        return format!(
            "Read {what} from {place} and compute a result with a GENERATED transform ({}, output shape '{}'). The \
             computation was written by a language model from a natural-language instruction and runs sandboxed.{tail}",
            compute.script_id,
            compute.output_shape.as_str()
        );
    }
    let mut what = match read.mode {
        ReadMode::Cells => format!("cells {}", read.range.as_ref().map_or("", |r| r.render())),
        ReadMode::RowByKey => {
            format!("the row where {} matches, {columns}", read.key_column.as_deref().unwrap_or_default())
        }
        ReadMode::Rows if read.filter.is_some() => format!("{columns}, filtered"),
        ReadMode::Rows => columns,
    };
    if let Some(limit) = read.limit.filter(|_| read.mode != ReadMode::Cells) {
        what.push_str(&format!(" (at most {limit} rows)"));
    }
    format!("Read {what} from {place}.{tail}")
}

fn describe_write(binding: &SheetBinding, write: &WriteSpec) -> String {
    let columns: Vec<&str> = write.columns.keys().map(String::as_str).collect();
    let columns = format!("columns {}", columns.join(", "));
    let what = match write.mode {
        WriteMode::SetCells => format!("{} explicit cell range(s)", write.cells.len()),
        WriteMode::AppendRow => format!("a new row with {columns}"),
        WriteMode::UpdateByKey => {
            format!("{columns} of the row where {} matches", write.key_column.as_deref().unwrap_or_default())
        }
    };
    let stored = match write.value_input_option {
        InputOption::Raw => "Values are stored as text (RAW).",
        InputOption::UserEntered => "Values are parsed by Sheets (USER_ENTERED).",
    };
    let generated = binding.compute.as_ref().map(|compute| {
        format!(
            " The values come from a GENERATED transform ({}), written by a language model from a natural-language \
             instruction and run sandboxed; it can only produce values for the columns named above.",
            compute.script_id
        )
    });
    format!(
        "WRITE: set {what} in {}. Columns not named here are left untouched. {stored}{} Needs approval.",
        place(binding),
        generated.unwrap_or_default()
    )
}

/// The operation of a binding: a GET, or a POST that needs approval, since
/// overwriting somebody's sheet is what approvals are for. A write that may
/// append is tried once: a repeated append adds the row twice.
///
/// The path is documentation; the executor serves the call from the binding.
pub(crate) fn compile(binding: &SheetBinding) -> OperationDefinition {
    let values = format!("/v4/spreadsheets/{}/values", binding.document.file_id);
    let mut op = OperationDefinition::new(&binding.name, if binding.write.is_some() { "POST" } else { "GET" });
    op.params = inputs(binding)
        .into_iter()
        .map(|(name, path)| ParamSpec {
            description: format!("Value of {path} (used by binding '{}')", binding.name),
            ..ParamSpec::string(name)
        })
        .collect();
    if let Some(read) = &binding.read {
        op.description = describe_read(binding, read);
        op.path = Some(format!("{values}/{}", read_range(binding, read)));
    }
    if let Some(write) = &binding.write {
        op.description = describe_write(binding, write);
        op.destructive = Some(true);
        let appends = write.mode == WriteMode::AppendRow;
        op.path = Some(if appends {
            format!("{values}/{}:append", table_range(binding))
        } else {
            format!("{values}:batchUpdate")
        });
        if appends || write.on_missing == OnMissingWrite::Append {
            op.retries = Some(RetryPolicy { attempts: 1, ..RetryPolicy::default() });
        }
    }
    op
}

/// Replace the bindings of a source and bring its operations up to date: raw
/// ones stay in place, those of removed bindings go with them.
pub(crate) fn set_bindings(source: &mut DataSourceDefinition, mut bindings: Vec<SheetBinding>) {
    let previous: BTreeSet<String> = source.bindings.iter().map(|b| b.name.clone()).collect();
    let now = Utc::now();
    bindings.iter_mut().for_each(|binding| binding.resolution.compiled_at = Some(now));

    let mut compiled: Vec<Option<OperationDefinition>> = bindings.iter().map(|b| Some(compile(b))).collect();
    let mut operations = Vec::new();
    for op in source.operations.drain(..) {
        let slot = compiled.iter_mut().find(|slot| slot.as_ref().is_some_and(|c| c.name == op.name));
        match slot.and_then(Option::take) {
            Some(fresh) => operations.push(fresh),
            None if previous.contains(&op.name) => {}
            None => operations.push(op),
        }
    }
    operations.extend(compiled.into_iter().flatten());
    source.operations = operations;
    source.bindings = bindings;
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    #[test]
    fn state_paths_become_usable_param_names() {
        for (path, expected) in [
            ("state.project.id", "project_id"),
            ("$.state.Owner Name", "owner_name"),
            ("$.a-b", "a_b"),
            ("state.2026.total", "v_2026_total"),
            ("state.!!", "value"),
        ] {
            assert_eq!(param_name(path), expected);
        }
    }

    fn binding(value: Value) -> SheetBinding {
        let mut base = json!({
            "name": "close_project", "document": {"file_id": "f1", "name": "Plan", "sheet": "Projects"},
            "schema": {"headers": ["id", "status"]},
        });
        base.as_object_mut().unwrap().extend(value.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn a_write_compiles_to_a_gated_post() {
        let write = |extra: Value| {
            let mut spec = json!({
                "key_column": "id", "key_value": {"from": "state.a.id"},
                "columns": {"status": {"from": "state.a_id"}, "id": {"literal": "{x}"}},
            });
            spec.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            compile(&binding(json!({"operation": "write", "write": spec})))
        };
        let op = write(json!({}));
        assert_eq!((op.method.as_str(), op.destructive, op.retries), ("POST", Some(true), None));
        assert_eq!(op.path.as_deref(), Some("/v4/spreadsheets/f1/values:batchUpdate"));
        let names: Vec<_> = op.params.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["a_id", "a_id_2"]);
        assert_eq!(op.params[1].description, "Value of state.a_id (used by binding 'close_project')");
        assert_eq!(
            op.description,
            "WRITE: set columns id, status of the row where id matches in tab 'Projects' of 'Plan'. Columns not named \
             here are left untouched. Values are stored as text (RAW). Needs approval."
        );
        assert_eq!(write(json!({"on_missing": "append"})).retries.map(|r| r.attempts), Some(1));
        let append = write(json!({"mode": "append_row", "key_column": null, "key_value": null}));
        assert_eq!(append.path.as_deref(), Some("/v4/spreadsheets/f1/values/Projects!A1:Z:append"));
        assert_eq!(append.retries.map(|r| r.attempts), Some(1));
    }

    #[test]
    fn replacing_bindings_keeps_raw_operations() {
        let read = |name: &str| binding(json!({"name": name, "operation": "read", "read": {"columns": ["id"]}}));
        let mut source = DataSourceDefinition::new("s", crate::model::SourceKind::Http, "https://x.example");
        source.operations = vec![OperationDefinition::new("get_values", "GET")];
        set_bindings(&mut source, vec![read("one"), read("two")]);
        let names = |s: &DataSourceDefinition| s.operations.iter().map(|o| o.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&source), ["get_values", "one", "two"]);
        assert!(source.bindings[0].resolution.compiled_at.is_some());
        set_bindings(&mut source, vec![read("renamed"), read("two")]);
        assert_eq!(names(&source), ["get_values", "two", "renamed"]);
        assert_eq!(source.operations[1].description, "Read columns id from tab 'Projects' of 'Plan'.");
    }

    #[test]
    fn sample_state_fills_the_inputs() {
        let binding = binding(json!({"operation": "read", "read": {
            "mode": "row_by_key", "columns": ["id"], "key_column": "id", "key_value": {"from": "state.items.1.id"},
        }}));
        let state = json!({"items": [{"id": 1}, {"id": 2}]});
        assert_eq!(Value::Object(params_from_state(&binding, state.as_object().unwrap())), json!({"items_1_id": 2}));
        assert_eq!(Value::Object(params_from_state(&binding, &Object::new())), json!({"items_1_id": null}));
    }
}

use std::collections::BTreeSet;

use carrier_core::{Error, Result, Value};

use super::{
    BindingKind, BindingTier, Clause, FilterGroup, FilterOp, InputOption, OnMissingWrite, ReadMode, ReadSpec,
    SheetBinding, TaggedValue, WriteMode, WriteSpec,
};
use crate::text::{py_repr, py_repr_list};

/// Calling convention of generated transforms. A stored script of another
/// version is refused instead of being called with the wrong arguments.
pub const SIGNATURE_VERSION: i64 = 1;

fn refuse<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Invalid(message.into()))
}

/// Validate a source's bindings, including that their names differ.
pub fn validate_bindings(bindings: &[SheetBinding]) -> Result<()> {
    let mut seen = BTreeSet::new();
    let duplicates: BTreeSet<&str> = bindings.iter().map(|b| b.name.as_str()).filter(|n| !seen.insert(*n)).collect();
    if !duplicates.is_empty() {
        let names: Vec<_> = duplicates.into_iter().collect();
        return refuse(format!("duplicate binding name(s): {}", names.join(", ")));
    }
    bindings.iter().try_for_each(validate_binding)
}

/// A name that survives both `{operation.path}` references and MCP tool names.
fn is_binding_name(name: &str) -> bool {
    name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Everything that can be checked without the network. A typo in a column name
/// is a form error here; at run time it would be a failed run or a write to
/// the wrong column.
pub fn validate_binding(binding: &SheetBinding) -> Result<()> {
    let name = &binding.name;
    if !is_binding_name(name) {
        return refuse(format!(
            "'{name}' is not a usable binding name: use lower snake case starting with a letter (a-z, 0-9, _), at \
             most 63 characters — the name becomes an operation name and an MCP tool name."
        ));
    }
    if name == "params" {
        return refuse(format!("'{name}' is reserved and cannot be a binding name."));
    }
    match (binding.operation, &binding.read, &binding.write) {
        (BindingKind::Read, None, _) => return refuse("a read binding needs a 'read' block"),
        (BindingKind::Read, _, Some(_)) => return refuse("a read binding must not carry a 'write' block"),
        (BindingKind::Write, _, None) => return refuse("a write binding needs a 'write' block"),
        (BindingKind::Write, Some(_), _) => return refuse("a write binding must not carry a 'read' block"),
        _ => {}
    }
    if binding.document.file_id.is_empty() {
        return refuse("document.file_id is required");
    }
    if binding.document.sheet.is_empty() {
        return refuse(
            "document.sheet (the tab title) is required — it is how the Sheets values API addresses a tab",
        );
    }
    validate_headers(binding)?;
    validate_compute(binding)?;
    let has_compute = binding.compute.is_some();
    match (&binding.read, &binding.write) {
        (Some(read), _) => validate_read(read, has_compute),
        (_, Some(write)) => validate_write(write),
        _ => Ok(()),
    }
}

fn validate_headers(binding: &SheetBinding) -> Result<()> {
    let headers = &binding.schema.headers;
    if binding.schema.header_row < 1 {
        return refuse("schema.header_row must be 1 or more");
    }
    if headers.is_empty() {
        return refuse(
            "schema.headers is empty — probe the sheet before saving a binding, so every column name is one the \
             sheet actually has",
        );
    }
    let mut seen = BTreeSet::new();
    let duplicates: BTreeSet<&String> = headers.iter().filter(|h| !h.is_empty() && !seen.insert(*h)).collect();
    if !duplicates.is_empty() {
        let names: Vec<_> = duplicates.into_iter().map(String::as_str).collect();
        return refuse(format!(
            "the header row has duplicate column name(s): {}. A binding resolves a column by name, so the names have \
             to be unique — rename them in the sheet and probe again.",
            names.join(", ")
        ));
    }
    for (place, column) in binding.referenced_columns() {
        if !headers.iter().any(|h| h == column) {
            return refuse(format!(
                "unknown column '{column}' in {place}: the sheet's header row has {}",
                py_repr_list(headers)
            ));
        }
    }
    Ok(())
}

fn is_blank(value: Option<&String>) -> bool {
    value.is_none_or(String::is_empty)
}

fn validate_read(read: &ReadSpec, has_compute: bool) -> Result<()> {
    let mode = read.mode.as_str();
    if read.limit == Some(0) {
        return refuse("read.limit must be 1 or more");
    }
    if read.mode == ReadMode::Cells {
        if read.range.is_none() {
            return refuse("read.range is required for mode 'cells'");
        }
        if !read.columns.is_empty() {
            return refuse("read.columns does not apply to mode 'cells' — a cell range is returned as-is");
        }
        if read.filter.is_some() {
            return refuse("read.filter does not apply to mode 'cells'");
        }
    } else {
        // A transform projects by itself; what it returns is checked instead.
        if read.columns.is_empty() && !has_compute {
            return refuse(format!(
                "read.columns is required for mode '{mode}': pick the columns to return, so the whole sheet is not \
                 handed to whatever consumes this"
            ));
        }
        if read.range.is_some() {
            return refuse(format!("read.range only applies to mode 'cells', not '{mode}'"));
        }
    }
    if read.mode == ReadMode::RowByKey {
        if is_blank(read.key_column.as_ref()) {
            return refuse("read.key_column is required for mode 'row_by_key'");
        }
        if read.key_value.is_none() {
            return refuse("read.key_value is required for mode 'row_by_key'");
        }
    } else if !is_blank(read.key_column.as_ref()) || read.key_value.is_some() {
        return refuse(format!("read.key_column / read.key_value only apply to mode 'row_by_key', not '{mode}'"));
    }
    match &read.filter {
        Some(_) if read.mode != ReadMode::Rows => {
            refuse(format!("read.filter only applies to mode 'rows', not '{mode}'"))
        }
        Some(filter) => validate_filter(filter),
        None => Ok(()),
    }
}

fn validate_filter(group: &FilterGroup) -> Result<()> {
    if group.clauses.is_empty() {
        return refuse(
            "a filter group with no clauses matches nothing meaningful — remove the filter, or give it at least one \
             clause",
        );
    }
    for clause in &group.clauses {
        match clause {
            Clause::Group(nested) => validate_filter(nested)?,
            Clause::One(one) => {
                if one.op == FilterOp::In && matches!(&one.value, TaggedValue::Literal(v) if !matches!(v, Value::Array(_))) {
                    return refuse(format!(
                        "filter on '{}' uses 'in', so its literal value must be a list",
                        one.column
                    ));
                }
            }
        }
    }
    Ok(())
}

fn validate_write(write: &WriteSpec) -> Result<()> {
    let mode = write.mode.as_str();
    if write.mode == WriteMode::SetCells {
        if write.cells.is_empty() {
            return refuse("write.cells is required for mode 'set_cells'");
        }
        if !write.columns.is_empty() {
            return refuse(
                "write.columns does not apply to mode 'set_cells' — name the ranges in write.cells instead",
            );
        }
    } else {
        if write.columns.is_empty() {
            return refuse(format!(
                "write.columns is required for mode '{mode}': name the columns to set. A column left out of the map \
                 is never touched, so an empty map writes nothing."
            ));
        }
        if !write.cells.is_empty() {
            return refuse(format!("write.cells only applies to mode 'set_cells', not '{mode}'"));
        }
    }
    if write.mode == WriteMode::UpdateByKey {
        let Some(key_column) = write.key_column.as_ref().filter(|c| !c.is_empty()) else {
            return refuse("write.key_column is required for mode 'update_by_key'");
        };
        if write.key_value.is_none() {
            return refuse("write.key_value is required for mode 'update_by_key'");
        }
        if write.on_missing == OnMissingWrite::Append && !write.columns.contains_key(key_column) {
            return refuse(format!(
                "on_missing 'append' would add a row with no value in the key column '{key_column}' — add it to \
                 write.columns, or use on_missing 'error'"
            ));
        }
    } else if !is_blank(write.key_column.as_ref()) || write.key_value.is_some() {
        return refuse(format!(
            "write.key_column / write.key_value only apply to mode 'update_by_key', not '{mode}'"
        ));
    }
    if write.allow_formulas && write.value_input_option != InputOption::UserEntered {
        return refuse(
            "allow_formulas only means anything with value_input_option 'USER_ENTERED' — with 'RAW' every value is \
             stored as inert text",
        );
    }
    Ok(())
}

/// The block and the tier have to agree in both directions: generated code
/// must never show up as a plain form, and a script tier needs its script.
fn validate_compute(binding: &SheetBinding) -> Result<()> {
    let tier = binding.resolution.tier;
    let fields = binding.compute_fields();
    let quoted = |names: &[&str]| names.iter().map(|n| py_repr(n)).collect::<Vec<_>>().join(", ");
    let Some(compute) = &binding.compute else {
        if tier == BindingTier::Script {
            return refuse(
                "resolution.tier is 'script' but the binding carries no 'compute' block — a tier-2 binding is its \
                 generated transform",
            );
        }
        if !fields.is_empty() {
            return refuse(format!(
                "this binding references compute field(s) {} but has no 'compute' block, so nothing would ever \
                 produce them",
                quoted(&fields)
            ));
        }
        return Ok(());
    };
    if tier != BindingTier::Script {
        return refuse(format!(
            "a binding with a 'compute' block is tier 2, so resolution.tier must be 'script', not '{}'",
            tier.as_str()
        ));
    }
    if compute.code.trim().is_empty() {
        return refuse("compute.code is empty");
    }
    if compute.signature_version != SIGNATURE_VERSION {
        return refuse(format!(
            "compute.signature_version is {}, but this backend calls transforms with signature version \
             {SIGNATURE_VERSION}. Recompile the binding — calling a script written against another signature would \
             mis-pass its arguments rather than fail.",
            compute.signature_version
        ));
    }
    if compute.content_hash.is_empty() {
        return refuse(
            "compute.content_hash is required — it is what a run records to identify the code that produced its \
             values",
        );
    }
    let Some(write) = &binding.write else { return Ok(()) };
    if write.mode == WriteMode::SetCells {
        return refuse(
            "a generated transform returns column values, and 'set_cells' addresses ranges directly — the two do not \
             combine. Use 'update_by_key' or 'append_row', where the binding's column map is the whitelist the \
             transform is held to.",
        );
    }
    if write.columns.is_empty() {
        return refuse(
            "a tier-2 write needs write.columns: it is the whitelist the generated transform is checked against at \
             run time, and without it the transform would have nowhere to write",
        );
    }
    let unknown: Vec<&str> = fields.into_iter().filter(|f| !write.columns.contains_key(*f)).collect();
    if !unknown.is_empty() {
        let columns: Vec<&str> = write.columns.keys().map(String::as_str).collect();
        return refuse(format!(
            "compute field(s) {} are referenced but are not columns of this write. A transform produces one value \
             per declared column, so the field names are the column names: {}",
            quoted(&unknown),
            columns.join(", ")
        ));
    }
    Ok(())
}

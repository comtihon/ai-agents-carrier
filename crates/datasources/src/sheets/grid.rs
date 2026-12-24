//! Pure rules over a grid of cells: no I/O, no clock.

use carrier_core::{Error, Object, Result, Value};
use carrier_expr::python_str;

use crate::model::{Clause, FilterGroup, FilterOp, Junction};
use crate::text::{py_repr_list, sha256_hex};

/// Rows of cells as the Sheets API returns them.
pub(crate) type Grid = Vec<Vec<Value>>;

/// 0 → `A`, 26 → `AA`.
pub(crate) fn column_letter(index: usize) -> String {
    let mut letters = Vec::new();
    let mut rest = index;
    loop {
        letters.push(char::from(b'A' + u8::try_from(rest % 26).unwrap_or_default()));
        if rest < 26 {
            break;
        }
        rest = rest / 26 - 1;
    }
    letters.iter().rev().collect()
}

/// `'My Tab'!A1:D20`; `end` may be empty.
pub(crate) fn a1_range(title: &str, start: &str, end: &str) -> String {
    let bare = title.chars().any(|c| c != '_') && title.chars().all(|c| c == '_' || c.is_alphanumeric());
    let title = if bare { title.to_owned() } else { format!("'{}'", title.replace('\'', "''")) };
    if end.is_empty() {
        format!("{title}!{start}")
    } else {
        format!("{title}!{start}:{end}")
    }
}

/// Hash of the header row, order included: a binding turns a column into a
/// position, so the same names in another order are another sheet to it.
pub fn header_fingerprint(headers: &[String]) -> String {
    let canonical = serde_json::to_string(headers).unwrap_or_default();
    format!("sha256:{}", sha256_hex(canonical.as_bytes()))
}

/// Refuse a sheet whose header row changed. There is no fallback: writing by
/// position anyway is how a column quietly fills with values of another one.
pub(crate) fn check_fingerprint(headers: &[String], expected: &str) -> Result<()> {
    if expected.is_empty() {
        return Err(Error::Invalid(
            "this binding has no header fingerprint, so drift cannot be detected — re-probe the sheet and save the \
             binding again"
                .into(),
        ));
    }
    if header_fingerprint(headers) == expected {
        return Ok(());
    }
    let now = if headers.is_empty() { "(none)".to_owned() } else { py_repr_list(headers) };
    Err(Error::Invalid(format!(
        "the sheet's header row has changed since this binding was saved, so its columns can no longer be trusted. \
         Headers now: {now}. Open the binding, probe the sheet again, check the column mappings and save it. (Nothing \
         was read or written.)"
    )))
}

/// Column names of the first row.
pub(crate) fn headers_of(grid: &[Vec<Value>]) -> Vec<String> {
    grid.first().map(|row| row.iter().map(python_str).collect()).unwrap_or_default()
}

/// Rows below the header row as records.
///
/// The API drops empty cells at the end of a row, so a short row is filled up:
/// zipping it as it is would shift or lose values. Cells beyond the headers
/// belong to no column.
pub(crate) fn to_records(rows: &[Vec<Value>], headers: &[String]) -> Vec<Object> {
    let blank = Value::String(String::new());
    let record = |row: &Vec<Value>| {
        let cell = |at: usize| row.get(at).unwrap_or(&blank).clone();
        headers.iter().enumerate().map(|(at, name)| (name.clone(), cell(at))).collect()
    };
    rows.iter().map(record).collect()
}

/// Keep only `columns`; all of them when none are named.
pub(crate) fn project(records: Vec<Object>, columns: &[String]) -> Vec<Object> {
    if columns.is_empty() {
        return records;
    }
    let pick = |record: Object| {
        let cell = |name: &String| record.get(name).cloned().unwrap_or_else(|| Value::String(String::new()));
        columns.iter().map(|name| (name.clone(), cell(name))).collect()
    };
    records.into_iter().map(pick).collect()
}

fn as_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(true) => "TRUE".into(),
        Value::Bool(false) => "FALSE".into(),
        other => python_str(other),
    }
}

/// Equality as a person filling in a form means it: `"5"` matches a cell
/// holding the number 5.
pub(crate) fn same(left: &Value, right: &Value) -> bool {
    left == right || as_text(left) == as_text(right)
}

fn as_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn compare(left: &Value, op: FilterOp, right: &Value) -> bool {
    let ordered = |by_number: fn(&f64, &f64) -> bool, by_text: fn(&String, &String) -> bool| match (
        as_number(left),
        as_number(right),
    ) {
        (Some(l), Some(r)) => by_number(&l, &r),
        _ => by_text(&as_text(left), &as_text(right)),
    };
    match op {
        FilterOp::Eq => same(left, right),
        FilterOp::Ne => !same(left, right),
        FilterOp::Lt => ordered(f64::lt, String::lt),
        FilterOp::Lte => ordered(f64::le, String::le),
        FilterOp::Gt => ordered(f64::gt, String::gt),
        FilterOp::Gte => ordered(f64::ge, String::ge),
        FilterOp::In => match right {
            Value::Array(options) => options.iter().any(|option| same(left, option)),
            other => !as_text(other).is_empty() && as_text(other).contains(&as_text(left)),
        },
        FilterOp::Contains => match left {
            Value::Array(items) => items.iter().any(|item| same(item, right)),
            other => as_text(other).contains(&as_text(right)),
        },
    }
}

/// Whether a record satisfies a filter; `inputs` holds values by state path.
pub(crate) fn matches(record: &Object, filter: &FilterGroup, inputs: &Object) -> Result<bool> {
    let mut results = Vec::with_capacity(filter.clauses.len());
    for clause in &filter.clauses {
        results.push(match clause {
            Clause::Group(group) => matches(record, group, inputs)?,
            Clause::One(clause) => {
                let cell = record.get(&clause.column).ok_or_else(|| {
                    Error::Invalid(format!(
                        "filter references column '{}', which the sheet does not have",
                        clause.column
                    ))
                })?;
                compare(cell, clause.op, &clause.value.resolve(inputs)?)
            }
        });
    }
    Ok(match filter.op {
        _ if results.is_empty() => true,
        Junction::And => results.into_iter().all(|r| r),
        Junction::Or => results.into_iter().any(|r| r),
    })
}

/// 1-based sheet row of the first match. `grid` starts at `header_row`.
///
/// Valid only until somebody inserts a row above it, so it is resolved in the
/// same call as the write that uses it and never kept.
pub(crate) fn find_row(grid: &[Vec<Value>], key_column: &str, key: &Value, header_row: u64) -> Result<Option<u64>> {
    if grid.is_empty() {
        return Ok(None);
    }
    let headers = headers_of(grid);
    let at = headers.iter().position(|h| h == key_column).ok_or_else(|| {
        let now = if headers.is_empty() { "empty".to_owned() } else { py_repr_list(&headers) };
        Error::Invalid(format!("key column '{key_column}' is not in the sheet's header row ({now})"))
    })?;
    let blank = Value::String(String::new());
    let found = grid[1..].iter().position(|row| same(row.get(at).unwrap_or(&blank), key));
    Ok(found.map(|offset| header_row + 1 + offset as u64))
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn grid(value: Value) -> Grid {
        serde_json::from_value(value).unwrap()
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    #[test]
    fn a1_notation() {
        for (index, letters) in [(0, "A"), (25, "Z"), (26, "AA"), (51, "AZ"), (52, "BA"), (701, "ZZ"), (702, "AAA")] {
            assert_eq!(column_letter(index), letters);
        }
        for (title, expected) in [
            ("Projects", "Projects!A1:Z"),
            ("Q1_2026", "Q1_2026!A1:Z"),
            ("My Tab", "'My Tab'!A1:Z"),
            ("Bob's", "'Bob''s'!A1:Z"),
            ("Übersicht", "Übersicht!A1:Z"),
            ("_", "'_'!A1:Z"),
        ] {
            assert_eq!(a1_range(title, "A1", "Z"), expected);
        }
    }

    #[test]
    fn ragged_rows_are_padded_and_surplus_cells_dropped() {
        let headers = names(&["a", "b", "c"]);
        let records = to_records(&grid(json!([[1, 2, 3], ["x"], [], [1, 2, 3, 4]])), &headers);
        assert_eq!(
            json!(records),
            json!([
                {"a": 1, "b": 2, "c": 3}, {"a": "x", "b": "", "c": ""}, {"a": "", "b": "", "c": ""}, {"a": 1, "b": 2, "c": 3},
            ])
        );
        assert_eq!(json!(project(records, &names(&["c"]))[0]), json!({"c": 3}));
    }

    #[test]
    fn the_fingerprint_matches_the_stored_format() {
        let headers = names(&["id", "Größe"]);
        let expected = format!("sha256:{}", sha256_hex("[\"id\",\"Größe\"]".as_bytes()));
        assert_eq!(header_fingerprint(&headers), expected);
        assert!(check_fingerprint(&headers, &expected).is_ok());
        let drifted = check_fingerprint(&names(&["Größe", "id"]), &expected).unwrap_err().to_string();
        assert!(drifted.contains("Headers now: 'Größe', 'id'."), "{drifted}");
        assert!(check_fingerprint(&headers, "").unwrap_err().to_string().contains("no header fingerprint"));
    }

    #[test]
    fn filters_compare_what_people_mean() {
        let record = json!({"status": "open", "hours": 6, "tags": "a,b", "done": true, "none": null});
        let record = record.as_object().unwrap();
        let inputs = json!({"state.min": "5"});
        let check = |filter: Value| {
            matches(record, &serde_json::from_value(filter).unwrap(), inputs.as_object().unwrap())
                .map_err(|e| e.to_string())
        };
        let one =
            |column: &str, op: &str, value: Value| json!({"clauses": [{"column": column, "op": op, "value": value}]});
        for (column, op, literal, expected) in [
            ("status", "eq", json!("open"), true),
            ("status", "ne", json!("open"), false),
            ("hours", "eq", json!("6"), true),
            ("hours", "gt", json!("5"), true),
            ("hours", "lt", json!("50"), true),
            ("hours", "gte", json!(6), true),
            ("status", "lte", json!("p"), true),
            ("done", "eq", json!("TRUE"), true),
            ("none", "eq", json!(""), true),
            ("status", "in", json!(["open", "x"]), true),
            ("hours", "in", json!(["6"]), true),
            ("status", "in", json!([]), false),
            ("tags", "contains", json!("b"), true),
            ("tags", "contains", json!("z"), false),
        ] {
            assert_eq!(check(one(column, op, json!({"literal": literal}))), Ok(expected), "{column} {op}");
        }
        assert_eq!(check(one("hours", "gt", json!({"from": "state.min"}))), Ok(true));
        assert!(check(one("hours", "gt", json!({"from": "state.max"}))).unwrap_err().contains("'state.max'"));
        assert!(check(one("gone", "eq", json!({"literal": 1}))).unwrap_err().contains("'gone'"));
        let nested = json!({"op": "or", "clauses": [
            {"column": "status", "value": {"literal": "closed"}},
            {"op": "and", "clauses": [{"column": "hours", "op": "gt", "value": {"literal": 5}}, {"column": "done", "value": {"literal": true}}]},
        ]});
        assert_eq!(check(nested), Ok(true));
    }

    #[test]
    fn finds_the_sheet_row() {
        let rows = grid(json!([["id", "s"], ["1", "a"], [2, "b"], [], ["2", "c"]]));
        assert_eq!(find_row(&rows, "id", &json!("2"), 1).unwrap(), Some(3));
        assert_eq!(find_row(&rows, "id", &json!("2"), 4).unwrap(), Some(6));
        assert_eq!(find_row(&rows, "id", &json!("9"), 1).unwrap(), None);
        assert_eq!(find_row(&[], "id", &json!("9"), 1).unwrap(), None);
        assert!(find_row(&rows, "key", &json!("9"), 1).unwrap_err().to_string().contains("('id', 's')"));
    }
}

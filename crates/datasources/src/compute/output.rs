use carrier_core::{Error, Object, Result, Value};

use crate::model::OutputShape;
use crate::text::{py_repr, sha256_hex, type_name};

fn refuse<T>(message: String) -> Result<T> {
    Err(Error::Invalid(message))
}

/// Compact JSON with sorted keys: what results are compared and hashed by.
pub(crate) fn canonical(value: &Value) -> String {
    let mut sorted = value.clone();
    sorted.sort_all_objects();
    sorted.to_string()
}

/// `sha256:…` of the canonical form.
pub(crate) fn hash(value: &Value) -> String {
    format!("sha256:{}", sha256_hex(canonical(value).as_bytes()))
}

/// Shape of a result for the log, never its values: they are somebody's data.
pub(super) fn summary(output: &Value) -> String {
    let keys = |row: &Object| row.keys().map(String::as_str).collect::<Vec<_>>().join(", ");
    match output {
        Value::Array(rows) => {
            let first = rows.first().and_then(Value::as_object).map(|row| format!(" keyed [{}]", keys(row)));
            format!("{} row(s){}", rows.len(), first.unwrap_or_default())
        }
        Value::Object(row) => format!("1 row keyed [{}]", keys(row)),
        other => type_name(other).to_owned(),
    }
}

fn check_flat(row: &Object, place: &str) -> Result<()> {
    match row.iter().find(|(_, value)| value.is_array() || value.is_object()) {
        Some((key, value)) => refuse(format!(
            "{place} puts {} in '{key}'; a cell holds a single value, so flatten it before returning",
            type_name(value)
        )),
        None => Ok(()),
    }
}

/// A read returns the shape the binding declares; it is never inferred, so a
/// result that happens to have one row does not change what steps receive.
pub(crate) fn check_read(output: &Value, shape: OutputShape) -> Result<()> {
    match (shape, output) {
        (OutputShape::Value, Value::Array(_) | Value::Object(_)) => refuse(format!(
            "this binding declares output shape 'value', so the transform must return a single number or string, not {}",
            type_name(output)
        )),
        (OutputShape::Value, _) => Ok(()),
        (OutputShape::Record, Value::Object(row)) => check_flat(row, "the returned record"),
        (OutputShape::Record, _) => refuse(format!(
            "this binding declares output shape 'record', so the transform must return one dict, not {}",
            type_name(output)
        )),
        (OutputShape::Records, Value::Array(rows)) => rows.iter().enumerate().try_for_each(|(index, row)| match row {
            Value::Object(row) => check_flat(row, &format!("the record at index {index}")),
            other => refuse(format!(
                "the transform returned {} at index {index}; output shape 'records' means a list of dicts",
                type_name(other)
            )),
        }),
        (OutputShape::Records, _) => refuse(format!(
            "this binding declares output shape 'records', so the transform must return a list of dicts, not {}",
            type_name(output)
        )),
    }
}

/// A write returns `{column: value}` for declared columns only.
///
/// This is what holds the column list, not the prompt. An extra column is an
/// error and not dropped: half of what was meant would be written while it
/// looks like success.
pub(crate) fn check_write<'a>(output: Value, columns: impl Iterator<Item = &'a String>) -> Result<Object> {
    let output = match output {
        Value::Array(mut rows) => match (rows.len(), rows.pop()) {
            (1, Some(row @ Value::Object(_))) => row,
            (_, None) => {
                return refuse(
                    "the transform returned an empty list; a write transform returns one {column: value} map".into(),
                );
            }
            (count, _) => {
                return refuse(format!(
                    "the transform returned {count} rows. A write binding writes one resolved row, so a multi-row result \
                     cannot be addressed — read with a tier-1 binding and write the rows from a separate step instead."
                ));
            }
        },
        other => other,
    };
    let Value::Object(row) = output else {
        return refuse(format!("a write transform must return a {{column: value}} map, not {}", type_name(&output)));
    };
    let allowed: Vec<&String> = columns.collect();
    let quoted = |names: Vec<&String>| names.iter().map(|n| py_repr(n)).collect::<Vec<_>>().join(", ");
    let unknown: Vec<&String> = row.keys().filter(|key| !allowed.contains(key)).collect();
    if !unknown.is_empty() {
        let allowed = if allowed.is_empty() { "none".to_owned() } else { quoted(allowed) };
        return refuse(format!(
            "the transform returned value(s) for column(s) this binding does not declare: {}. A write only ever touches \
             the columns named in its column map ({allowed}), so a value for anything else is refused rather than \
             dropped. Add the column to the binding, or stop returning it.",
            quoted(unknown)
        ));
    }
    check_flat(&row, "the returned write map")?;
    Ok(row)
}

/// The author's rows and the four shapes real sheets produce and samples lack:
/// an empty row, missing trailing cells, a number stored as text, and a
/// repeated key.
pub(super) fn adversarial_rows(headers: &[String], sample: &[Vec<Value>]) -> Vec<Vec<Value>> {
    let width = headers.len();
    if width == 0 {
        return sample.to_vec();
    }
    let blank = Value::from("");
    let mut rows = sample.to_vec();
    rows.iter_mut().for_each(|row| row.resize(width, blank.clone()));
    let repeated = rows.first().cloned().unwrap_or_else(|| vec![Value::from("42"); width]);
    rows.extend([vec![blank; width], vec![Value::from("42")], vec![Value::from("1,234"); width], repeated]);
    rows
}

/// Refuse code that computes something else than what was approved.
pub(crate) fn compare_golden(expected: &Value, actual: &Value) -> Result<()> {
    let (expected, actual) = (canonical(expected), canonical(actual));
    if expected == actual {
        return Ok(());
    }
    let head = |text: String| text.chars().take(800).collect::<String>();
    refuse(format!(
        "this binding's golden fixture no longer reproduces: the transform returns a different result for the same \
         sample rows than it did when it was approved. Review the new output before activating it — the computation has \
         changed, whether or not the instruction did.\nexpected: {}\nactual:   {}",
        head(expected),
        head(actual)
    ))
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    #[test]
    fn a_read_keeps_its_declared_shape() {
        use OutputShape::{Record, Records, Value as One};
        for (shape, output, expected) in [
            (Records, json!([{"a": 1}]), None),
            (Records, json!([]), None),
            (Records, json!({"a": 1}), Some("a list of dicts, not dict")),
            (Records, json!([1]), Some("returned int at index 0")),
            (Records, json!([{"a": [1]}]), Some("the record at index 0 puts list in 'a'")),
            (Record, json!({"a": null}), None),
            (Record, json!([{"a": 1}]), Some("must return one dict, not list")),
            (One, json!(1.5), None),
            (One, json!({"a": 1}), Some("a single number or string, not dict")),
        ] {
            let error = check_read(&output, shape).err().map(|e| e.to_string());
            match expected {
                None => assert_eq!(error, None, "{output}"),
                Some(text) => assert!(error.as_deref().unwrap_or_default().contains(text), "{output}: {error:?}"),
            }
        }
    }

    #[test]
    fn a_write_stays_inside_its_columns() {
        let columns = ["status".to_owned(), "owner".to_owned()];
        let check = |output: Value| check_write(output, columns.iter()).map(Value::Object).map_err(|e| e.to_string());
        assert_eq!(check(json!([{"status": "x"}])), Ok(json!({"status": "x"})));
        for (output, expected) in [
            (json!({"status": "x", "email": 1, "id": 2}), "does not declare: 'email', 'id'. A write only ever touches the columns named in its column map ('status', 'owner')"),
            (json!([]), "empty list"),
            (json!([{}, {}]), "returned 2 rows"),
            (json!("x"), "map, not str"),
            (json!({"status": {"a": 1}}), "puts dict in 'status'"),
        ] {
            assert!(check(output.clone()).unwrap_err().contains(expected), "{output}");
        }
    }

    #[test]
    fn fixtures_contain_what_real_sheets_do() {
        let headers = ["a".to_owned(), "b".to_owned()];
        assert_eq!(
            json!(adversarial_rows(&headers, &[vec![json!(1)]])),
            json!([[1, ""], ["", ""], ["42"], ["1,234", "1,234"], [1, ""]])
        );
        assert_eq!(json!(adversarial_rows(&headers, &[])), json!([["", ""], ["42"], ["1,234", "1,234"], ["42", "42"]]));
    }

    #[test]
    fn golden_outputs_ignore_only_key_order() {
        assert!(compare_golden(&json!({"a": 1, "b": 2}), &json!({"b": 2, "a": 1})).is_ok());
        let error = compare_golden(&json!([1]), &json!([2])).unwrap_err().to_string();
        assert!(error.ends_with("expected: [1]\nactual:   [2]"), "{error}");
    }
}

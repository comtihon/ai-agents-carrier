//! SQL text, parameters and rows of BigQuery operations.

use chrono::DateTime;

use carrier_core::{json, Error, Object, Result, Value};
use carrier_expr::python_str;

use crate::model::{OperationDefinition, ParamType};
use crate::template::Scope;

/// The statement without comments, and the same with every literal and quoted
/// identifier blanked.
fn strip(sql: &str) -> (String, String) {
    let (mut body, mut words) = (String::new(), String::new());
    let mut rest = sql;
    let end_of = |text: &str, close: &str| text.find(close).map_or(text.len(), |at| at + close.len());
    while let Some(c) = rest.chars().next() {
        let skipped = if rest.starts_with("--") || c == '#' {
            Some(rest.find('\n').unwrap_or(rest.len()))
        } else {
            rest.strip_prefix("/*").map(|comment| 2 + end_of(comment, "*/"))
        };
        if let Some(length) = skipped {
            body.push(' ');
            words.push(' ');
            rest = &rest[length..];
            continue;
        }
        let quoted = if let Some(text) = rest.strip_prefix("'''") {
            3 + end_of(text, "'''")
        } else if let Some(text) = rest.strip_prefix("\"\"\"") {
            3 + end_of(text, "\"\"\"")
        } else if matches!(c, '\'' | '"' | '`') {
            let mut escaped = false;
            let close = rest[1..].char_indices().find(|(_, next)| {
                let closes = *next == c && !escaped;
                escaped = *next == '\\' && !escaped;
                closes
            });
            close.map_or(rest.len(), |(at, _)| at + 2)
        } else {
            0
        };
        let length = if quoted > 0 {
            words.push_str("''");
            quoted
        } else {
            words.push(c);
            c.len_utf8()
        };
        body.push_str(&rest[..length]);
        rest = &rest[length..];
    }
    (body, words)
}

/// Refuse a statement that is obviously no read. A courtesy with a readable
/// message; what holds is BigQuery's own verdict in the dry run.
pub(crate) fn check_reads(sql: &str, op: &str) -> Result<()> {
    let (body, words) = strip(sql);
    let body = body.trim();
    if body.is_empty() {
        return Err(Error::Invalid(format!("operation '{op}' has an empty sql statement.")));
    }
    let head = body.trim_start_matches(|c: char| c == '(' || c.is_whitespace()).to_uppercase();
    if !(head.starts_with("SELECT") || head.starts_with("WITH")) {
        let first: String = body.split_whitespace().next().unwrap_or_default().chars().take(32).collect();
        return Err(Error::Invalid(format!(
            "operation '{op}' must be a SELECT (or a WITH ending in one); it starts with '{first}'."
        )));
    }
    match forbidden(&words) {
        Some(word) => Err(Error::Invalid(format!(
            "operation '{op}' contains '{word}', which a bigquery data source will not run. These sources are \
             read-only."
        ))),
        None => Ok(()),
    }
}

/// The first statement keyword that changes something. A part of a dotted name
/// (`t.update`) is a column.
fn forbidden(words: &str) -> Option<&'static str> {
    const WORDS: [&str; 12] = [
        "INSERT", "UPDATE", "DELETE", "MERGE", "TRUNCATE", "DROP", "ALTER", "CREATE", "GRANT", "REVOKE", "EXPORT",
        "LOAD",
    ];
    let tokens: Vec<&str> = words
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .filter(|token| !token.is_empty())
        .collect();
    tokens.iter().enumerate().find_map(|(at, token)| {
        let is = |word: &str| token.eq_ignore_ascii_case(word);
        if is("CALL") {
            return Some("CALL");
        }
        if is("EXECUTE") && tokens.get(at + 1).is_some_and(|next| next.eq_ignore_ascii_case("IMMEDIATE")) {
            return Some("EXECUTE IMMEDIATE");
        }
        WORDS.into_iter().find(|word| is(word))
    })
}

/// Declared parameters as named query parameters. BigQuery treats them as
/// values, never as syntax, and one the caller made up is not bound at all. An
/// optional one without a value is NULL, so `@x IS NULL` tests for it.
pub(crate) fn bind(op: &OperationDefinition, scope: &Scope) -> Result<Vec<Value>> {
    let bound = op.params.iter().map(|spec| {
        let kind = match spec.kind {
            ParamType::String => "STRING",
            ParamType::Number => "NUMERIC",
            ParamType::Boolean => "BOOL",
            ParamType::Array | ParamType::Object => {
                return Err(Error::Invalid(format!(
                    "param '{}' is declared '{}', which a bigquery operation cannot bind. Use string, number or boolean.",
                    spec.name,
                    spec.kind.as_str()
                )));
            }
        };
        let value = scope.param(&spec.name).map(|value| match value {
            Value::Bool(b) => b.to_string(),
            other => python_str(other),
        });
        Ok(json!({"name": spec.name, "parameterType": {"type": kind}, "parameterValue": {"value": value}}))
    });
    bound.collect()
}

/// A row (`{"f": [{"v": …}]}`) as a record keyed by column.
pub(crate) fn record(fields: &[Value], row: &Value) -> Value {
    let cells = row.get("f").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let named = fields.iter().zip(cells).map(|(field, cell)| {
        let name = field.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
        (name, cell_value(field, cell.get("v").unwrap_or(&Value::Null)))
    });
    Value::Object(named.collect::<Object>())
}

fn cell_value(field: &Value, value: &Value) -> Value {
    if let (Some("REPEATED"), Value::Array(items)) = (field.get("mode").and_then(Value::as_str), value) {
        return items.iter().map(|item| scalar(field, item.get("v").unwrap_or(&Value::Null))).collect();
    }
    scalar(field, value)
}

/// Decimals stay text, their digits matter more than their type.
fn scalar(field: &Value, value: &Value) -> Value {
    let kind = field.get("type").and_then(Value::as_str).unwrap_or_default();
    if matches!(kind, "RECORD" | "STRUCT") && value.is_object() {
        let fields = field.get("fields").and_then(Value::as_array).cloned().unwrap_or_default();
        return record(&fields, value);
    }
    let Value::String(text) = value else { return value.clone() };
    let parsed = match kind {
        "INTEGER" | "INT64" => text.parse::<i64>().ok().map(|n| json!(n)),
        "FLOAT" | "FLOAT64" => text.parse::<f64>().ok().filter(|n| n.is_finite()).map(|n| json!(n)),
        "BOOLEAN" | "BOOL" => Some(json!(text.eq_ignore_ascii_case("true"))),
        "TIMESTAMP" => text.parse::<i64>().ok().and_then(DateTime::from_timestamp_micros).map(|at| {
            let format = if at.timestamp_subsec_micros() == 0 {
                "%Y-%m-%d %H:%M:%S+00:00"
            } else {
                "%Y-%m-%d %H:%M:%S%.6f+00:00"
            };
            json!(at.format(format).to_string())
        }),
        "DATETIME" => Some(json!(text.replacen('T', " ", 1))),
        "JSON" => serde_json::from_str(text).ok(),
        _ => None,
    };
    parsed.unwrap_or_else(|| value.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_reads_pass_the_text_check() {
        for sql in [
            "SELECT 1",
            "  -- note\n(select a from b)",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "SELECT 'insert' AS label",
            "SELECT * FROM t WHERE s = 'deleted; DROP TABLE x'",
            "SELECT t.update FROM `my-project.drop.create` t",
            "/* DELETE */ SELECT updated_at # drop\nFROM t",
            "SELECT \"it\\\"s DROP\"",
            "SELECT '''a 'DROP' b'''",
        ] {
            assert_eq!(check_reads(sql, "op"), Ok(()), "{sql}");
        }
        for (sql, expected) in [
            ("", "operation 'op' has an empty sql statement."),
            ("-- nothing", "operation 'op' has an empty sql statement."),
            ("DELETE FROM t WHERE 1=1", "operation 'op' must be a SELECT (or a WITH ending in one); it starts with 'DELETE'."),
            ("SELECT 1; drop table t", "operation 'op' contains 'DROP', which a bigquery data source will not run. These sources are read-only."),
            ("SELECT 1; EXECUTE  IMMEDIATE 'x'", "operation 'op' contains 'EXECUTE IMMEDIATE', which a bigquery data source will not run. These sources are read-only."),
            ("WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x", "operation 'op' contains 'INSERT', which a bigquery data source will not run. These sources are read-only."),
        ] {
            assert_eq!(check_reads(sql, "op").unwrap_err().to_string(), expected, "{sql}");
        }
    }

    #[test]
    fn decodes_rows_by_schema() {
        let field = |name: &str, kind: &str| json!({"name": name, "type": kind});
        let mut tags = field("tags", "STRING");
        tags["mode"] = json!("REPEATED");
        let mut nested = field("who", "RECORD");
        nested["fields"] = json!([field("id", "INTEGER")]);
        let fields = [
            field("n", "INTEGER"),
            field("f", "FLOAT"),
            field("b", "BOOLEAN"),
            field("d", "NUMERIC"),
            field("t", "TIMESTAMP"),
            field("dt", "DATETIME"),
            field("none", "STRING"),
            tags,
            nested,
        ];
        let row = json!({"f": [
            {"v": "42"}, {"v": "1.5"}, {"v": "true"}, {"v": "10.250"}, {"v": "1767225600000000"}, {"v": "2026-01-01T10:00:00"},
            {"v": null}, {"v": [{"v": "a"}, {"v": "b"}]}, {"v": {"f": [{"v": "7"}]}},
        ]});
        assert_eq!(
            record(&fields, &row),
            json!({
                "n": 42, "f": 1.5, "b": true, "d": "10.250", "t": "2026-01-01 00:00:00+00:00", "dt": "2026-01-01 10:00:00",
                "none": null, "tags": ["a", "b"], "who": {"id": 7},
            })
        );
    }
}

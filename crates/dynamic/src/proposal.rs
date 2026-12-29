//! `proposed_change`: exact edits in files a job may not push itself.

use carrier_core::{json, Object, Value};
use carrier_expr::python_str;

use crate::outcome::says_nothing;
use crate::text::{clip, shorten};

const MAX_EDITS: usize = 50;
const MAX_PATH: usize = 500;
const MAX_TEXT: usize = 8000;
const MAX_REASON: usize = 4000;

/// The change as `{reason, edits: [{path, find, replace, all}]}`; `None` when
/// the agent has none, and an error when what it wrote cannot be used.
pub(crate) fn read(value: &Value) -> Result<Option<Value>, String> {
    let parsed;
    let fields = match value {
        Value::Object(fields) => fields,
        Value::String(text) if !says_nothing(text) => {
            parsed = object_in(text).ok_or("it is text, not an object with `edits`")?;
            &parsed
        }
        Value::String(_) | Value::Null | Value::Bool(false) => return Ok(None),
        Value::Array(list) if list.is_empty() => return Ok(None),
        _ => return Err("it is not an object with `edits`".into()),
    };
    let edits = match fields.get("edits") {
        Some(Value::Array(edits)) => edits.as_slice(),
        None | Some(Value::Null) => &[],
        Some(_) => return Err("`edits` is not a list".into()),
    };
    if edits.is_empty() {
        // A reason alone changes nothing.
        return Ok(None);
    }
    if edits.len() > MAX_EDITS {
        return Err(format!("it has {} edits, at most {MAX_EDITS} are possible", edits.len()));
    }
    let edits =
        edits.iter().enumerate().map(|(at, edit)| read_edit(edit).map_err(|why| format!("edit {}: {why}", at + 1)));
    let edits = edits.collect::<Result<Vec<_>, _>>()?;
    let reason = fields.get("reason").filter(|r| !r.is_null()).map(python_str).unwrap_or_default();
    Ok(Some(json!({"reason": shorten(reason.trim(), MAX_REASON), "edits": edits})))
}

/// JSON text, perhaps as a block of Markdown.
fn object_in(text: &str) -> Option<Object> {
    let text = text.trim();
    let text =
        text.strip_prefix("```").and_then(|t| t.strip_suffix("```")).map_or(text, |t| t.trim_start_matches("json"));
    serde_json::from_str(text).ok()
}

fn read_edit(edit: &Value) -> Result<Value, String> {
    let text = |key: &str| edit.get(key).and_then(Value::as_str).ok_or_else(|| format!("`{key}` is not text"));
    let (path, find, replace) = (text("path")?.trim(), text("find")?, text("replace")?);
    if path.is_empty() || path.len() > MAX_PATH {
        return Err("`path` is empty or too long".into());
    }
    if find.is_empty() || find.len().max(replace.len()) > MAX_TEXT {
        return Err(format!("`find` is empty, or a text has more than {MAX_TEXT} bytes"));
    }
    let all = match edit.get("all") {
        Some(Value::Bool(all)) => *all,
        Some(Value::String(all)) => all.trim().eq_ignore_ascii_case("true"),
        _ => false,
    };
    Ok(json!({"path": path, "find": find, "replace": replace, "all": all}))
}

/// The change for a person, when nothing else takes care of it.
pub(crate) fn question(change: &Value) -> String {
    let edits = change["edits"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut paths: Vec<&str> = edits.iter().filter_map(|edit| edit["path"].as_str()).collect();
    paths.sort_unstable();
    paths.dedup();
    let reason = change["reason"].as_str().unwrap_or_default();
    format!(
        "The work needs changes in files the agents may not push ({}). Reason: {}",
        clip(&paths.join(", "), 1000),
        if reason.is_empty() { "none given" } else { reason }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_read_however_the_agent_wrote_it() {
        let edit = json!({"path": "ci.yml", "find": "22", "replace": "24", "all": false});
        let change = json!({"reason": "why", "edits": [edit]});
        let loose =
            json!({"reason": " why ", "edits": [{"path": " ci.yml", "find": "22", "replace": "24", "all": "False"}]});
        for written in [change.clone(), json!(change.to_string()), json!(format!("```json\n{change}\n```")), loose] {
            assert_eq!(read(&written), Ok(Some(change.clone())), "{written}");
        }
        for nothing in [
            json!(null),
            json!(""),
            json!("None"),
            json!("n/a"),
            json!(false),
            json!([]),
            json!({}),
            json!({"edits": []}),
        ] {
            assert_eq!(read(&nothing), Ok(None), "{nothing}");
        }
        let with = |key: &str, value: Value| {
            let mut edit = edit.clone();
            edit[key] = value;
            json!({"edits": [edit]})
        };
        for bad in [
            json!("bump node to 24"),
            json!(true),
            json!([1]),
            json!({"edits": "x"}),
            json!({"edits": vec![edit.clone(); MAX_EDITS + 1]}),
            with("path", json!(" ")),
            with("find", json!("")),
            with("replace", json!(null)),
            with("replace", json!("x".repeat(MAX_TEXT + 1))),
        ] {
            assert!(read(&bad).is_err(), "{bad}");
        }
    }
}

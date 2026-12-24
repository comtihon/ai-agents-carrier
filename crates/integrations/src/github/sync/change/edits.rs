//! A proposed change: exact replacements in files, as an agent reports them.

use std::collections::BTreeMap;

use carrier_core::Value;
use serde::Deserialize;

const MAX_EDITS: usize = 50;
const MAX_PATH: usize = 500;
const MAX_TEXT: usize = 8000;

/// `{reason, edits: [{path, find, replace, all}]}`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(super) struct Change {
    #[serde(default)]
    pub reason: String,
    pub edits: Vec<Edit>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(super) struct Edit {
    pub path: String,
    /// The text as it is, which must occur once.
    pub find: String,
    pub replace: String,
    /// Replace every occurrence instead.
    #[serde(default)]
    pub all: bool,
}

impl Change {
    /// The error says what is wrong with it.
    pub fn of(value: &Value) -> Result<Self, String> {
        let parsed = match value {
            Value::Null => return Err("no change was proposed".into()),
            Value::String(text) => serde_json::from_str(text),
            other => Self::deserialize(other),
        };
        let change = parsed.map_err(|error| format!("the proposed change cannot be read: {error}"))?;
        if change.edits.is_empty() || change.edits.len() > MAX_EDITS {
            return Err(format!("a change has 1 to {MAX_EDITS} edits, not {}", change.edits.len()));
        }
        for edit in &change.edits {
            if edit.path.is_empty() || edit.path.len() > MAX_PATH || edit.path.chars().any(char::is_control) {
                return Err("an edit has no usable path".into());
            }
            if edit.find.is_empty() || edit.find.len().max(edit.replace.len()) > MAX_TEXT {
                return Err(format!("{}: find needs text, at most {MAX_TEXT} bytes as replace", edit.path));
            }
            if edit.find == edit.replace {
                return Err(format!("{}: an edit replaces text with itself", edit.path));
            }
        }
        Ok(change)
    }

    /// The edits of each file, in order.
    pub fn by_path(&self) -> BTreeMap<&str, Vec<&Edit>> {
        let mut files: BTreeMap<&str, Vec<&Edit>> = BTreeMap::new();
        for edit in &self.edits {
            files.entry(&edit.path).or_default().push(edit);
        }
        files
    }
}

/// Where `find` is in `text`, overlaps included: `aa` is twice in `aaa`.
fn occurrences(text: &str, find: &str) -> usize {
    text.char_indices().filter(|(at, _)| text[*at..].starts_with(find)).count()
}

/// `text` after `edits`, each made on the result of the one before.
pub(super) fn apply(text: &str, edits: &[&Edit]) -> Result<String, String> {
    let mut text = text.to_owned();
    for (at, edit) in edits.iter().enumerate() {
        let count = occurrences(&text, &edit.find);
        let which = || format!("{}: the text to find of edit {}", edit.path, at + 1);
        if count == 0 {
            return Err(format!("{} is not in the file", which()));
        }
        if count > 1 && !edit.all {
            return Err(format!("{} is there {count} times; quote more of it, or set all", which()));
        }
        text = text.replace(&edit.find, &edit.replace);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn edit(find: &str, replace: &str, all: bool) -> Edit {
        Edit { path: "a.yml".into(), find: find.into(), replace: replace.into(), all }
    }

    #[test]
    fn text_is_found_exactly_once_unless_all_is_set() {
        let apply = |text: &str, edits: &[Edit]| apply(text, &edits.iter().collect::<Vec<_>>());
        assert_eq!(apply("a: 1\nb: 1\n", &[edit("a: 1", "a: 2", false)]).unwrap(), "a: 2\nb: 1\n");
        assert_eq!(apply("x 1 1", &[edit("1", "2", true)]).unwrap(), "x 2 2");
        // Each edit sees what the ones before left.
        assert_eq!(apply("a", &[edit("a", "b", false), edit("b", "c", false)]).unwrap(), "c");
        assert!(apply("x 1 1", &[edit("1", "2", false)]).unwrap_err().contains("2 times"));
        assert!(apply("aaa", &[edit("aa", "b", false)]).unwrap_err().contains("2 times"));
        assert!(apply("x", &[edit("y", "z", true)]).unwrap_err().contains("not in the file"));
    }

    #[test]
    fn what_cannot_be_a_change_is_refused() {
        let good = json!({"path": "a.yml", "find": "1", "replace": "2"});
        let change = json!({"reason": "why", "edits": [good]});
        assert_eq!(Change::of(&change).unwrap().edits, [edit("1", "2", false)]);
        assert_eq!(Change::of(&json!(change.to_string())).unwrap().reason, "why");
        let with = |key: &str, value: Value| {
            let mut edit = good.clone();
            edit[key] = value;
            json!({"edits": [edit]})
        };
        for bad in [
            json!(null),
            json!("none"),
            json!([]),
            json!({"edits": []}),
            json!({"edits": vec![good.clone(); MAX_EDITS + 1]}),
            with("path", json!("")),
            with("path", json!("a\nb")),
            with("find", json!("")),
            with("find", json!("2")),
            with("find", json!(null)),
            with("replace", json!("x".repeat(MAX_TEXT + 1))),
        ] {
            assert!(Change::of(&bad).is_err(), "{bad}");
        }
    }
}

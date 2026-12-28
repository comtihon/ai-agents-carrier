//! Merging the files in which a project names its dependencies.
//!
//! The text is merged line by line, neighbouring dependencies entry by entry.
//! The result only counts when reading it gives what merging the parsed files
//! gives: a merge of lines alone may add an entry twice or break the syntax.

use carrier_core::{Object, Value};

use super::entries::{merge_one, merged_order, ours_stays, requirement, settle, Entry, JSON_STRING};
use super::text;
use super::toml::parse as parse_toml;

/// How the content of a manifest is read.
type Read = fn(&str) -> Option<Value>;

/// The reader for a file name; `None` when it is not a known manifest.
pub(super) fn reader(name: &str) -> Option<Read> {
    match name {
        "pyproject.toml" | "Cargo.toml" => Some(parse_toml),
        "package.json" => Some(json_without_repeats),
        _ if name.starts_with("requirements") && name.ends_with(".txt") => Some(requirements),
        _ => None,
    }
}

/// Parse JSON in which no object has a key twice, which `serde_json` accepts.
fn json_without_repeats(text: &str) -> Option<Value> {
    fn keys(value: &Value) -> usize {
        match value {
            Value::Object(object) => object.len() + object.values().map(keys).sum::<usize>(),
            Value::Array(list) => list.iter().map(keys).sum(),
            _ => 0,
        }
    }
    let value = serde_json::from_str(text).ok()?;
    let written = JSON_STRING.captures_iter(text).filter(|string| string.get(1).is_some()).count();
    (written == keys(&value)).then_some(value)
}

/// Merge the texts before, ours, theirs; the error says why not.
pub(super) fn merge(read: Read, texts: [&str; 3]) -> Result<String, String> {
    let undecided = || "both sides changed the same dependency, or lines next to it, in different ways".to_owned();
    let merged = text::merge(texts, &settle).ok_or_else(undecided)?;
    let [Some(base), Some(ours), Some(theirs)] = texts.map(read) else {
        return Err("it cannot be parsed".into());
    };
    let expected = three_way(&mut Vec::new(), Some(base), Some(ours), Some(theirs)).map_err(|()| undecided())?;
    match (read(&merged), expected) {
        (Some(merged_value), Some(expected)) if sorted(merged_value.clone()) == sorted(expected.clone()) => Ok(merged),
        _ => Err("its lines and its dependencies do not merge to the same result".into()),
    }
}

/// Whether the value at `path` is about dependencies.
fn about_dependencies(path: &[String]) -> bool {
    path.iter().any(|key| {
        let key = key.to_lowercase();
        key.ends_with("dependencies") || key == "dependency-groups" || key == "overrides"
    }) || path == ["build-system", "requires"]
}

/// Merge parsed manifests; `Err` when a value needs a decision. `path` leads
/// to the values.
pub(super) fn three_way(
    path: &mut Vec<String>,
    base: Option<Value>,
    ours: Option<Value>,
    theirs: Option<Value>,
) -> Result<Option<Value>, ()> {
    merge_one(base, ours, theirs, |base, ours, theirs| both_changed(path, base, ours, theirs))
}

fn both_changed(path: &mut Vec<String>, base: Option<Value>, ours: Value, theirs: Value) -> Result<Value, ()> {
    match (ours, theirs) {
        (Value::Object(ours), Value::Object(theirs)) => {
            let base = match base {
                None => Object::new(),
                Some(Value::Object(base)) => base,
                Some(_) => return Err(()),
            };
            let keys = |o: &Object| o.keys().cloned().collect::<Vec<_>>();
            let mut merged = Object::new();
            for key in merged_order(&keys(&ours), &keys(&theirs)) {
                let of = |side: &Object| side.get(&key).cloned();
                path.push(key.clone());
                let value = three_way(path, of(&base), of(&ours), of(&theirs))?;
                path.pop();
                merged.extend(value.map(|value| (key, value)));
            }
            Ok(merged.into())
        }
        (Value::Array(ours), Value::Array(theirs)) if about_dependencies(path) => {
            let base = match base {
                None => Vec::new(),
                Some(Value::Array(base)) => base,
                Some(_) => return Err(()),
            };
            merge_lists(&base, &ours, &theirs)
        }
        (Value::String(ours), Value::String(theirs)) if about_dependencies(path) && ours_stays(&ours, &theirs) => {
            Ok(ours.into())
        }
        _ => Err(()),
    }
}

/// Merge lists of Python requirements.
fn merge_lists(base: &[Value], ours: &[Value], theirs: &[Value]) -> Result<Value, ()> {
    let [base, ours, theirs] = [requirements_of(base)?, requirements_of(ours)?, requirements_of(theirs)?];
    let keys = |side: &[(Entry, String)]| side.iter().map(|(entry, _)| entry.key.clone()).collect::<Vec<_>>();
    let mut merged = Vec::new();
    for key in merged_order(&keys(&ours), &keys(&theirs)) {
        let of = |side: &[(Entry, String)]| side.iter().find(|(entry, _)| entry.key == key).cloned();
        let both = |_, ours: (Entry, String), theirs: (Entry, String)| {
            ours_stays(&ours.0.value, &theirs.0.value).then_some(ours).ok_or(())
        };
        merged.extend(merge_one(of(&base), of(&ours), of(&theirs), both)?.map(|(_, text)| Value::String(text)));
    }
    Ok(merged.into())
}

/// The Python requirements in a list; `Err` for anything else in it.
fn requirements_of(list: &[Value]) -> Result<Vec<(Entry, String)>, ()> {
    let read = |value: &Value| {
        let text = value.as_str()?;
        Some((requirement(text)?, text.to_owned()))
    };
    let entries: Vec<_> = list.iter().map(read).collect::<Option<_>>().ok_or(())?;
    let twice = entries.iter().enumerate().any(|(i, (e, _))| entries[..i].iter().any(|(other, _)| other.key == e.key));
    if twice {
        Err(())
    } else {
        Ok(entries)
    }
}

/// `requirements.txt`: requirements, and everything else as it is.
fn requirements(text: &str) -> Option<Value> {
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let (entries, other): (Vec<&str>, Vec<&str>) = lines.partition(|line| requirement(line).is_some());
    Some(carrier_core::json!({"dependencies": entries, "other": other}))
}

/// Lists in one order: where an entry was added does not matter.
fn sorted(value: Value) -> Value {
    match value {
        Value::Array(list) => {
            let mut list: Vec<Value> = list.into_iter().map(sorted).collect();
            list.sort_by_key(Value::to_string);
            list.into()
        }
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.into_iter().map(|(key, value)| (key, sorted(value))).collect();
            fields.sort_by(|a, b| a.0.cmp(&b.0));
            fields.into_iter().collect::<Object>().into()
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merged(name: &str, texts: [&str; 3]) -> Result<String, String> {
        merge(reader(name).unwrap(), texts)
    }

    fn pyproject(httpx: &str, uvicorn: &str, version: &str) -> String {
        format!(
            "[project]\nname = \"app\"\nversion = \"{version}\"\n# Keep sorted.\ndependencies = [\n    \
             \"httpx{httpx}\",\n    \"uvicorn[standard]{uvicorn}\",\n]\n"
        )
    }

    #[test]
    fn formatting_and_comments_stay() {
        let texts = [
            pyproject(">=0.28", ">=0.40", "1.0"),
            pyproject(">=0.29", ">=0.40", "1.0"),
            pyproject(">=0.28", ">=0.44", "1.1"),
        ];
        let result = merged("pyproject.toml", texts.each_ref().map(String::as_str));
        assert_eq!(result, Ok(pyproject(">=0.29", ">=0.44", "1.1")));
    }

    #[test]
    fn the_newer_version_of_the_pull_request_stays_and_an_older_one_is_reported() {
        let cargo = |v: &str| format!("[package]\nname = \"a\"\n\n[dependencies]\nserde = \"{v}\"\n");
        let [base, new, newer] = [cargo("1.0"), cargo("1.1"), cargo("1.2")];
        assert_eq!(merged("Cargo.toml", [&base, &newer, &new]), Ok(newer.clone()));
        assert!(merged("Cargo.toml", [&base, &new, &newer]).is_err());
        // Not a dependency: nobody knows which one is meant.
        let own = |v: &str| format!("[package]\nname = \"a\"\nversion = \"{v}\"\n");
        assert!(merged("Cargo.toml", [&own("1.0"), &own("1.2"), &own("1.1")]).is_err());
    }

    #[test]
    fn an_entry_both_sides_added_is_not_there_twice() {
        let json = |first: &str, last: &str| {
            format!(
                "{{\n  \"dependencies\": {{\n{first}    \"b\": \"1.0.0\",\n    \"c\": \"1.0.0\",\n    \"d\": \
                 \"1.0.0\"{last}\n  }}\n}}\n"
            )
        };
        let texts = [json("", ""), json("    \"x\": \"1.0.0\",\n", ""), json("", ",\n    \"x\": \"1.0.0\"")];
        assert!(merged("package.json", texts.each_ref().map(String::as_str)).is_err());
    }

    #[test]
    fn requirements_files() {
        let texts = ["-r x.txt\na==1.0\nb>=1.0\n", "-r x.txt\na==1.1\nb>=1.0\n", "-r x.txt\na==1.0\nb>=1.2\n"];
        assert_eq!(merged("requirements-dev.txt", texts).as_deref(), Ok("-r x.txt\na==1.1\nb>=1.2\n"));
        let texts = texts.map(|text| text.replacen("-r x.txt\n", "", 1) + "    --hash=sha256:00\n");
        assert!(merged("requirements.txt", texts.each_ref().map(String::as_str)).is_ok());
        assert!(reader("go.mod").is_none());
    }
}

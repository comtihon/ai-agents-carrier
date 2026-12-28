//! The equality filters of [`carrier_core::ports::Repository`], for both
//! databases.

use carrier_core::{Error, Object, Result, Value};
use mongodb::bson::{doc, Bson, Document};

use crate::codec::{encode_value, parse_date};

/// One `field == value` condition.
#[derive(Debug, Clone)]
pub(crate) struct Condition {
    path: String,
    /// What the field may hold: a date given as text matches both a stored
    /// date and the same text.
    accepted: Vec<Bson>,
}

impl Condition {
    pub(crate) fn new(path: &str, value: &Value) -> Result<Self> {
        if path.split('.').any(|segment| segment.is_empty() || segment.starts_with('$')) {
            return Err(Error::Invalid(format!("'{path}' is not a field path")));
        }
        if value.is_object() || value.is_array() {
            return Err(Error::Invalid(format!("the filter on '{path}' must be a plain value, not {value}")));
        }
        let date = value.as_str().and_then(parse_date);
        let path = if path == "id" { "_id" } else { path };
        Ok(Self { path: path.to_owned(), accepted: [encode_value(value)?].into_iter().chain(date).collect() })
    }

    pub(crate) fn all(filter: &Object) -> Result<Vec<Self>> {
        filter.iter().map(|(path, value)| Self::new(path, value)).collect()
    }

    /// As in MongoDB, a missing field equals null and a list matches when one
    /// of its items does.
    pub(crate) fn matches(&self, document: &Document) -> bool {
        let mut found = Vec::new();
        let segments: Vec<_> = self.path.split('.').collect();
        collect(document, &segments, &mut found);
        if found.is_empty() {
            return self.accepted.contains(&Bson::Null);
        }
        found.iter().any(|value| match value {
            Bson::Array(items) => items.iter().any(|item| self.accepts(item)),
            value => self.accepts(value),
        })
    }

    fn accepts(&self, value: &Bson) -> bool {
        self.accepted.iter().any(|accepted| equal(accepted, value))
    }
}

/// The conditions as a MongoDB filter. Values are never read as operators.
pub(crate) fn to_filter(conditions: impl IntoIterator<Item = Condition>) -> Document {
    conditions.into_iter().map(|c| (c.path, Bson::Document(doc! {"$in": c.accepted}))).collect()
}

fn collect<'a>(document: &'a Document, path: &[&str], found: &mut Vec<&'a Bson>) {
    let Some((first, rest)) = path.split_first() else { return };
    let Some(value) = document.get(first) else { return };
    match value {
        value if rest.is_empty() => found.push(value),
        Bson::Document(inner) => collect(inner, rest, found),
        Bson::Array(items) => items.iter().filter_map(Bson::as_document).for_each(|d| collect(d, rest, found)),
        _ => {}
    }
}

/// Numbers compare by value whatever their width.
fn equal(a: &Bson, b: &Bson) -> bool {
    match (integer(a), integer(b)) {
        (Some(a), Some(b)) => a == b,
        (Some(i), None) | (None, Some(i)) => a.as_f64().or(b.as_f64()).is_some_and(|f| f == i as f64),
        (None, None) => a == b,
    }
}

fn integer(value: &Bson) -> Option<i64> {
    value.as_i64().or_else(|| value.as_i32().map(i64::from))
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn matches(path: &str, value: Value) -> bool {
        let document = doc! {
            "_id": "a", "n": 3, "wide": 3_i64, "f": 3.0, "none": null, "tags": ["x", "y"],
            "at": parse_date("2026-01-01T00:00:00Z"), "at_text": "2026-01-01T00:00:00Z",
            "source": {"repo_id": "r"}, "members": [{"id": 1}, {"id": 2}],
        };
        Condition::new(path, &value).unwrap().matches(&document)
    }

    #[test]
    fn matches_like_mongodb() {
        for (path, value, expected) in [
            ("id", json!("a"), true),
            ("n", json!(3), true),
            ("n", json!(3.0), true),
            ("wide", json!(3), true),
            ("f", json!(3), true),
            ("n", json!("3"), false),
            ("none", json!(null), true),
            ("missing", json!(null), true),
            ("missing", json!(1), false),
            ("n", json!(null), false),
            ("tags", json!("y"), true),
            ("tags", json!("z"), false),
            ("at", json!("2026-01-01T01:00:00+01:00"), true),
            ("at_text", json!("2026-01-01T00:00:00Z"), true),
            ("source.repo_id", json!("r"), true),
            ("source.other", json!(null), true),
            ("members.id", json!(2), true),
            ("members.id", json!(3), false),
        ] {
            assert_eq!(matches(path, value.clone()), expected, "{path} == {value}");
        }
    }

    #[test]
    fn refuses_operators_and_compound_values() {
        for (path, value) in [("$where", json!("1")), ("a.$x", json!(1)), ("a..b", json!(1)), ("", json!(1))] {
            assert!(Condition::new(path, &value).is_err(), "{path}");
        }
        assert!(Condition::new("a", &json!({"$ne": 1})).is_err());
        assert!(Condition::new("a", &json!([1])).is_err());
    }
}

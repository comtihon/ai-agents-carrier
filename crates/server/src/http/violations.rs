//! Everything that is wrong with a body, not only what comes first.
//!
//! `serde` stops at the first error. So a wrong value is replaced by one the
//! type takes, in a copy that is thrown away, and the body is read again.

use carrier_core::{json, Value};
use serde::de::DeserializeOwned;
use serde_path_to_error::Segment;

use super::error::Violation;

/// Errors reported for one body.
const MAX_REPORTED: usize = 20;

struct Found {
    /// Without the field of a `missing` error in it, unlike in `violation`.
    violation: Violation,
    /// The values the type names in its error, for a choice.
    choices: Vec<Value>,
}

fn at<'v>(value: &'v Value, loc: &[Value]) -> Option<&'v Value> {
    loc.iter().try_fold(value, |value, step| match step {
        Value::String(key) => value.get(key.as_str()),
        step => value.get(usize::try_from(step.as_u64()?).ok()?),
    })
}

/// Put `new` at `loc`, whose parent must exist.
fn put(value: &mut Value, loc: &[Value], new: Value) -> bool {
    let Some((last, parents)) = loc.split_last() else { return false };
    let parent = parents.iter().try_fold(value, |value, step| match step {
        Value::String(key) => value.get_mut(key.as_str()),
        step => value.get_mut(usize::try_from(step.as_u64()?).ok()?),
    });
    match (parent, last) {
        (Some(Value::Object(fields)), Value::String(key)) => {
            fields.insert(key.clone(), new);
            true
        }
        (Some(Value::Array(items)), index) => {
            let slot = index.as_u64().and_then(|index| items.get_mut(usize::try_from(index).ok()?));
            slot.map(|slot| *slot = new).is_some()
        }
        _ => false,
    }
}

fn read<T: DeserializeOwned>(body: &Value, sent: &Value) -> Result<T, Box<Found>> {
    serde_path_to_error::deserialize(body).map_err(|error| {
        let mut loc: Vec<Value> = Vec::new();
        for segment in error.path() {
            match segment {
                Segment::Seq { index } => loc.push((*index).into()),
                Segment::Map { key } => loc.push(key.as_str().into()),
                Segment::Enum { variant } => loc.push(variant.as_str().into()),
                Segment::Unknown => {}
            }
        }
        let text = error.into_inner().to_string();
        let missing = text.strip_prefix("missing field `").and_then(|rest| rest.split('`').next());
        let input = at(sent, &loc).cloned().unwrap_or_default();
        let (kind, msg, choices) = match missing {
            Some(field) => {
                loc.push(field.into());
                ("missing", "Field required".to_owned(), Vec::new())
            }
            None => {
                let expected = text.split_once("expected").map_or("", |(_, expected)| expected);
                let choices = expected.split('`').skip(1).step_by(2).map(Value::from).collect();
                ("value_error", text, choices)
            }
        };
        Box::new(Found { violation: Violation { kind, loc, msg, input }, choices })
    })
}

/// Deserialize `sent`, or say what is wrong with it. An error that may only
/// come from a replaced value is never reported; when no replacement fits,
/// the list ends there.
pub fn typed<T: DeserializeOwned>(sent: &Value) -> Result<T, Vec<Violation>> {
    let mut found = match read::<T>(sent, sent) {
        Ok(value) => return Ok(value),
        Err(found) => found,
    };
    let mut body = sent.clone();
    let mut all: Vec<Violation> = Vec::new();
    loop {
        let loc = found.violation.loc.clone();
        let plain = [Value::Null, json!(""), json!(0), json!(false), json!([]), json!({})];
        let candidates: Vec<Value> = found.choices.into_iter().chain(plain).collect();
        let mut wrong = found.violation;
        wrong.loc.insert(0, "body".into());
        all.push(wrong);
        if all.len() == MAX_REPORTED {
            return Err(all);
        }
        // The next error, once a replacement took this one away.
        let next = candidates.into_iter().find_map(|new| {
            let mut repaired = body.clone();
            if !put(&mut repaired, &loc, new) {
                return None;
            }
            let next = read::<T>(&repaired, sent).err();
            let same = next.as_ref().is_some_and(|next| next.violation.loc.starts_with(&loc));
            (!same).then_some((repaired, next))
        });
        let Some((repaired, Some(next))) = next else { return Err(all) };
        let about_replaced = |known: &Violation| known.loc[1..].starts_with(&next.violation.loc);
        if all.iter().any(about_replaced) {
            return Err(all);
        }
        (body, found) = (repaired, next);
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Colour {
        Red,
        Blue,
    }

    #[derive(Debug, Deserialize)]
    #[serde(try_from = "u32")]
    struct Even(#[expect(dead_code, reason = "only read into")] u32);

    impl TryFrom<u32> for Even {
        type Error = String;

        fn try_from(number: u32) -> Result<Self, String> {
            if number % 2 == 0 {
                Ok(Self(number))
            } else {
                Err("must be even".into())
            }
        }
    }

    #[derive(Debug, Deserialize)]
    #[expect(dead_code, reason = "only read into")]
    struct Item {
        id: String,
        colour: Colour,
        size: Option<Even>,
    }

    #[derive(Debug, Deserialize)]
    #[expect(dead_code, reason = "only read into")]
    struct Order {
        name: String,
        items: Vec<Item>,
        count: u32,
        item: Item,
    }

    fn report(body: Value) -> Vec<String> {
        let all = typed::<Order>(&body).map(drop).unwrap_err();
        let line = |v: &Violation| {
            let loc: Vec<String> =
                v.loc.iter().map(|l| l.as_str().map_or_else(|| l.to_string(), str::to_owned)).collect();
            format!("{} {} {}", v.kind, loc.join("."), v.input)
        };
        all.iter().map(line).collect()
    }

    #[test]
    fn every_error_is_reported_once_with_what_was_sent() {
        let body = json!({
            "name": 7,
            "items": [{ "id": "a", "colour": "green", "size": 3 }, { "colour": "red" }],
            "item": { "id": "b", "colour": "blue" },
        });
        let first = r#"{"colour":"red"}"#;
        assert_eq!(
            report(body.clone()),
            [
                "value_error body.name 7".to_owned(),
                r#"value_error body.items.0.colour "green""#.into(),
                "value_error body.items.0.size 3".into(),
                format!("missing body.items.1.id {first}"),
                format!("missing body.count {body}"),
            ]
        );
    }

    #[test]
    fn nothing_is_made_up_about_replaced_values() {
        // No simple value stands for an item, so what follows stays unsaid.
        assert_eq!(report(json!({ "name": 1, "item": "x", "items": 2 })).len(), 2);
        assert_eq!(report(json!("x")), ["value_error body \"x\""]);
    }
}

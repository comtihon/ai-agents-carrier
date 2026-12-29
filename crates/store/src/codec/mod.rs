//! Conversion between models and BSON documents.
//!
//! The serde form of a model is its wire format, where a point in time is
//! text. In MongoDB it is a BSON date, or date comparisons, TTL indexes and
//! the other readers of the collection break. [`encode`] makes that
//! distinction from the types: a `DateTime` field becomes a date, a string that
//! merely looks like one stays a string.

mod decode;
mod encode;

use carrier_core::model::Document as Model;
use carrier_core::ports::Versioned;
use carrier_core::{Error, Result, Value};
use mongodb::bson::{Bson, Document};
use serde::Serialize;

use crate::query::Condition;

pub(crate) use decode::{from_document, to_json};

/// What to do with data BSON cannot hold: integers above `i64::MAX` and NUL
/// characters in keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unrepresentable {
    /// Refuse, so nothing is altered silently.
    Reject,
    /// Store the nearest float, drop the NUL: for read models, where a display
    /// value must not fail the run it belongs to.
    Approximate,
}

pub(crate) fn encode<T: Serialize + ?Sized>(value: &T, policy: Unrepresentable) -> Result<Bson> {
    value.serialize(encode::Encoder(policy)).map_err(|e| Error::Invalid(e.to_string()))
}

/// The stored form of `item`: its fields, with the id as `_id`.
pub(crate) fn to_document<T: Model>(item: &T) -> Result<Document> {
    match encode(item, Unrepresentable::Reject) {
        Ok(Bson::Document(fields)) => Ok(with_id(item.id(), fields)),
        Ok(_) => Err(Error::Internal(format!("{} '{}' is not an object", T::KIND, item.id()))),
        Err(e) => Err(Error::Invalid(format!("{} '{}' cannot be stored: {e}", T::KIND, item.id()))),
    }
}

/// Field of a stored definition that every write of this crate gives a new
/// value. It is no part of any model, so it never reaches the API. Other
/// carrier versions ignore it and drop it when they write.
const REVISION: &str = "_rev";

/// [`to_document`] as a new version of the stored definition.
pub(crate) fn to_new_version<T: Model>(item: &T) -> Result<Document> {
    let mut document = to_document(item)?;
    document.insert(REVISION, uuid::Uuid::new_v4().simple().to_string());
    Ok(document)
}

/// What adding to the counters of a stored definition writes.
pub(crate) struct Addition {
    pub counters: Document,
    /// The other fields, for when there is no such document yet.
    pub others: Document,
    pub revision: Document,
}

impl Addition {
    pub fn of<T: Model>(item: &T, counters: &[&str]) -> Result<Self> {
        let mut others = to_new_version(item)?;
        others.remove("_id");
        let mut revision = Document::new();
        revision.extend(others.remove(REVISION).map(|value| (REVISION.to_owned(), value)));
        let mut added = Document::new();
        for name in counters {
            let whole = others.remove(name).and_then(|value| whole_number(&value));
            let whole = whole.ok_or_else(|| Error::Internal(format!("'{name}' of a {} is no counter", T::KIND)))?;
            added.insert(*name, whole);
        }
        Ok(Self { counters: added, others, revision })
    }

    /// Do to `stored` what the database would.
    pub fn apply(self, stored: &mut Document) -> Result<()> {
        for (name, added) in self.counters {
            let before = match stored.get(&name) {
                None => 0,
                Some(value) => whole_number(value)
                    .ok_or_else(|| Error::Internal(format!("the stored '{name}' is no whole number")))?,
            };
            stored.insert(name, before.saturating_add(whole_number(&added).unwrap_or_default()));
        }
        stored.extend(self.revision);
        Ok(())
    }
}

fn whole_number(value: &Bson) -> Option<i64> {
    match value {
        Bson::Int32(value) => Some((*value).into()),
        Bson::Int64(value) => Some(*value),
        _ => None,
    }
}

/// Read a stored definition together with the mark of its version.
pub(crate) fn to_versioned<T: Model>(document: Document) -> Result<Versioned<T>> {
    let version = document.get(REVISION).cloned().map_or(Value::Null, to_json);
    Ok(Versioned { item: to_model(document)?, version })
}

/// Holds while the stored definition is of `version`.
pub(crate) fn is_version(version: &Value) -> Result<Condition> {
    Condition::new(REVISION, version)
}

/// Read a stored definition. The error names the document.
pub(crate) fn to_model<T: Model>(mut document: Document) -> Result<T> {
    document.remove(REVISION);
    let id = document.get_str("_id").unwrap_or_default().to_owned();
    from_document(document).map_err(|e| Error::Internal(format!("stored {} '{id}' cannot be read: {e}", T::KIND)))
}

/// Read many, leaving out the ones that cannot be read: one malformed document
/// must not take the whole list down.
pub(crate) fn to_models<T: Model>(documents: impl IntoIterator<Item = Document>) -> Vec<T> {
    let read = documents.into_iter().map(to_model);
    read.filter_map(|item| item.inspect_err(|e| tracing::error!("{e}")).ok()).collect()
}

/// Read many, or none when one cannot be read.
pub(crate) fn to_all_models<T: Model>(documents: impl IntoIterator<Item = Document>) -> Result<Vec<T>> {
    documents.into_iter().map(to_model).collect()
}

pub(crate) fn with_id(id: &str, fields: Document) -> Document {
    let mut document = Document::new();
    document.insert("_id", id);
    document.extend(fields.into_iter().filter(|(k, _)| k != "id" && k != "_id"));
    document
}

/// The date `text` denotes, if it is RFC 3339.
pub(crate) fn parse_date(text: &str) -> Option<Bson> {
    let date = chrono::DateTime::parse_from_rfc3339(text).ok()?;
    Some(Bson::DateTime(date_from(date.to_utc())))
}

pub(crate) fn date_from(date: chrono::DateTime<chrono::Utc>) -> mongodb::bson::DateTime {
    mongodb::bson::DateTime::from_millis(date.timestamp_millis())
}

/// Encode an untyped value; see [`encode`].
pub(crate) fn encode_value(value: &Value) -> Result<Bson> {
    encode(value, Unrepresentable::Reject)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use carrier_core::json;
    use chrono::{DateTime, Utc};
    use mongodb::bson::doc;
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Kind {
        Plain,
        Pair(i32, String),
        Named { at: DateTime<Utc> },
        Wrapped(u8),
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type")]
    enum Tagged {
        A { at: DateTime<Utc> },
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Inner {
        seen_at: DateTime<Utc>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Item {
        id: String,
        created_at: DateTime<Utc>,
        gone_at: Option<DateTime<Utc>>,
        tagged: Tagged,
        kinds: Vec<Kind>,
        dates: BTreeMap<String, DateTime<Utc>>,
        by_number: BTreeMap<u8, bool>,
        small: u64,
        big: i64,
        ratio: f64,
        whole: f64,
        config: Value,
        #[serde(flatten)]
        inner: Inner,
        #[serde(flatten)]
        rest: carrier_core::Object,
    }

    impl Model for Item {
        const COLLECTION: &'static str = "items";
        const KIND: &'static str = "item";
        fn id(&self) -> &str {
            &self.id
        }
    }

    const TEXT: &str = "2026-01-02T03:04:05.678Z";

    fn item() -> Item {
        let at: DateTime<Utc> = TEXT.parse().unwrap();
        Item {
            id: "a".into(),
            created_at: at,
            gone_at: None,
            tagged: Tagged::A { at },
            kinds: vec![Kind::Plain, Kind::Pair(1, "x".into()), Kind::Named { at }, Kind::Wrapped(3)],
            dates: BTreeMap::from([("d".into(), at)]),
            by_number: BTreeMap::from([(7, true)]),
            small: 5,
            big: 1 << 40,
            ratio: 0.1,
            whole: 2.0,
            config: json!({"text": TEXT, "a.b": {"$x": [1, 2.0, null]}, "$oid": "x"}),
            inner: Inner { seen_at: at },
            rest: json!({"extra": TEXT}).as_object().unwrap().clone(),
        }
    }

    #[test]
    fn typed_dates_become_bson_dates_and_text_stays_text() {
        let at = parse_date(TEXT).unwrap();
        let expected = doc! {
            "_id": "a",
            "created_at": at.clone(),
            "gone_at": null,
            "tagged": {"type": "A", "at": at.clone()},
            "kinds": ["plain", {"pair": [1, "x"]}, {"named": {"at": at.clone()}}, {"wrapped": 3}],
            "dates": {"d": at.clone()},
            "by_number": {"7": true},
            "small": 5_i32,
            "big": 1_i64 << 40,
            "ratio": 0.1,
            "whole": 2.0,
            "config": {"text": TEXT, "a.b": {"$x": [1, 2.0, null]}, "$oid": "x"},
            "seen_at": at,
            "extra": TEXT,
        };
        assert_eq!(to_document(&item()).unwrap(), expected);
    }

    #[test]
    fn a_document_survives_the_round_trip() {
        assert_eq!(to_model::<Item>(to_document(&item()).unwrap()).unwrap(), item());
    }

    #[test]
    fn integers_and_floats_stay_what_they_are() {
        let value = json!([0, -1, i32::MAX, i64::MAX, i64::MIN, 1.0, 1e300, 0.1]);
        let back = to_json(encode_value(&value).unwrap());
        assert_eq!(back, value);
        assert!(back[5].is_f64() && back[2].is_i64());
    }

    #[test]
    fn what_bson_cannot_hold_is_refused_or_approximated() {
        let error = encode_value(&json!({"n": u64::MAX})).unwrap_err();
        assert!(error.to_string().contains("18446744073709551615"), "{error}");
        assert!(encode_value(&json!({"a\0b": 1})).is_err());
        let lossy = encode(&json!({"n": u64::MAX, "a\0b": 1}), Unrepresentable::Approximate).unwrap();
        assert_eq!(lossy, Bson::Document(doc! {"ab": 1, "n": u64::MAX as f64}));
    }

    #[test]
    fn an_unreadable_document_is_named_and_skipped_in_lists() {
        let broken = doc! {"_id": "b", "created_at": 5};
        let error = to_model::<Item>(broken.clone()).unwrap_err().to_string();
        assert!(error.starts_with("stored item 'b' cannot be read"), "{error}");
        assert_eq!(to_models::<Item>([broken, to_document(&item()).unwrap()]), vec![item()]);
    }
}

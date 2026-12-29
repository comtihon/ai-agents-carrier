use carrier_core::{Object, Value};
use chrono::SecondsFormat;
use mongodb::bson::{Bson, Document};
use serde::de::DeserializeOwned;

/// Read a document into its model, with `_id` as `id`.
pub(crate) fn from_document<T: DeserializeOwned>(mut document: Document) -> serde_json::Result<T> {
    if let Some(id) = document.remove("_id") {
        document.insert("id", id);
    }
    serde_json::from_value(to_json(Bson::Document(document)))
}

/// Plain JSON, never extended JSON: a date becomes RFC 3339 text, and a stored
/// `{"$oid": ...}` stays the object it is.
pub(crate) fn to_json(value: Bson) -> Value {
    match value {
        Bson::Double(n) => n.into(),
        Bson::String(s) | Bson::Symbol(s) => s.into(),
        Bson::Array(items) => items.into_iter().map(to_json).collect(),
        Bson::Document(fields) => fields.into_iter().map(|(k, v)| (k, to_json(v))).collect::<Object>().into(),
        Bson::Boolean(b) => b.into(),
        Bson::Int32(n) => n.into(),
        Bson::Int64(n) => n.into(),
        Bson::DateTime(date) => match chrono::DateTime::from_timestamp_millis(date.timestamp_millis()) {
            Some(date) => date.to_rfc3339_opts(SecondsFormat::AutoSi, true).into(),
            None => Value::Null,
        },
        Bson::ObjectId(id) => id.to_hex().into(),
        Bson::Decimal128(n) => n.to_string().into(),
        Bson::Binary(binary) => String::from_utf8(binary.bytes).map_or(Value::Null, Value::from),
        _ => Value::Null,
    }
}

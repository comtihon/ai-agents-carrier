//! Lenient readers for hand-written step fields. The editor sends an emptied
//! field as `""` or `null` and numbers as text; all of them mean "not set".

use carrier_core::{Object, Value};
use serde::{Deserialize, Deserializer};

/// A non-blank text; numbers and booleans are written out.
pub fn text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    match Value::deserialize(d)? {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s).filter(|s| !s.trim().is_empty())),
        Value::Number(n) => Ok(Some(n.to_string())),
        Value::Bool(b) => Ok(Some(b.to_string())),
        Value::Array(_) | Value::Object(_) => Err(serde::de::Error::custom("expected a text")),
    }
}

/// Like [`text`], trimmed and in lower case, for the names of closed sets.
pub fn keyword<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned + Default>(d: D) -> Result<T, D::Error> {
    match text(d)? {
        None => Ok(T::default()),
        Some(word) => T::deserialize(Value::String(word.trim().to_lowercase())).map_err(serde::de::Error::custom),
    }
}

/// A number, also one written as text.
pub fn as_number(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    };
    number.filter(|n| n.is_finite())
}

/// [`as_number`]; unreadable values mean "not set".
pub fn number<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    Ok(as_number(&Value::deserialize(d)?))
}

/// A positive whole number; zero, negative and unreadable values mean "no limit".
pub fn count<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Ok(number(d)?.filter(|n| *n >= 1.0).map(|n| n as u64))
}

/// A positive number of seconds.
pub fn seconds<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    Ok(number(d)?.filter(|n| *n > 0.0))
}

/// Off unless switched on.
pub fn flag<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(carrier_expr::truthy(&Value::deserialize(d)?))
}

/// A switch that tells "off" from "not set".
pub fn choice<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    let value = Value::deserialize(d)?;
    Ok((!value.is_null() && value != "").then(|| carrier_expr::truthy(&value)))
}

/// `null` reads as the empty object.
pub fn object<'de, D: Deserializer<'de>>(d: D) -> Result<Object, D::Error> {
    Ok(Option::<Object>::deserialize(d)?.unwrap_or_default())
}

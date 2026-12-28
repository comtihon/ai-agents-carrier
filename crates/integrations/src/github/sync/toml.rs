//! TOML as JSON values.

use carrier_core::{Object, Value};
use toml_edit::{DocumentMut, Item, TableLike, Value as Toml};

/// The document, or `None` when it is not TOML.
pub(super) fn parse(text: &str) -> Option<Value> {
    Some(table(text.parse::<DocumentMut>().ok()?.as_table()))
}

fn table(fields: &dyn TableLike) -> Value {
    fields.iter().map(|(key, item)| (key.to_owned(), from_item(item))).collect::<Object>().into()
}

fn from_item(item: &Item) -> Value {
    match item {
        Item::None => Value::Null,
        Item::Value(value) => from_value(value),
        Item::Table(fields) => table(fields),
        Item::ArrayOfTables(tables) => tables.iter().map(|fields| table(fields)).collect(),
    }
}

fn from_value(value: &Toml) -> Value {
    match value {
        Toml::String(text) => text.value().as_str().into(),
        Toml::Integer(number) => (*number.value()).into(),
        Toml::Float(number) => (*number.value()).into(),
        Toml::Boolean(flag) => (*flag.value()).into(),
        Toml::Datetime(time) => time.value().to_string().into(),
        Toml::Array(list) => list.iter().map(from_value).collect(),
        Toml::InlineTable(fields) => table(fields),
    }
}

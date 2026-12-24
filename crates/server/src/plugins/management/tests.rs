use std::collections::BTreeSet;
use std::fmt;

use carrier_core::{json, Object, Value};
use serde::de::{DeserializeOwned, Error as _, Visitor};
use serde::{forward_to_deserialize_any, Deserializer};

use super::catalogue::catalogue;
use super::Toolbox;

#[derive(Debug)]
struct Seen;

impl fmt::Display for Seen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the fields were seen")
    }
}

impl std::error::Error for Seen {}

impl serde::de::Error for Seen {
    fn custom<T: fmt::Display>(_: T) -> Self {
        Self
    }
}

struct Fields<'a>(&'a mut Vec<&'static str>);

impl<'de> Deserializer<'de> for Fields<'_> {
    type Error = Seen;

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        fields: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Seen> {
        self.0.extend(fields);
        Err(Seen)
    }

    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Seen> {
        Err(Seen::custom("arguments must be a struct"))
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option unit
        unit_struct newtype_struct seq tuple tuple_struct map enum identifier ignored_any
    }
}

/// The names a type of arguments reads, aliases included.
pub fn fields_of<A: DeserializeOwned>() -> Vec<&'static str> {
    let mut fields = Vec::new();
    let _ = A::deserialize(Fields(&mut fields));
    fields
}

/// Both directions: a tool without a class, a class without a tool, and a
/// class that is not the published one.
#[test]
fn every_tool_is_published_with_the_permission_it_checks() {
    let toolbox = Toolbox::default();
    let have: BTreeSet<String> = toolbox.0.values().map(|t| format!("{} {:?}", t.name, t.permission)).collect();
    let published: BTreeSet<String> =
        catalogue().tools.iter().map(|t| format!("{} {:?}", t.name, t.permission)).collect();
    assert_eq!(have, published);
    assert_eq!(catalogue().tools.len(), 93);
}

/// A handler that reads an argument clients are not told about, or ignores
/// one they are.
#[test]
fn handlers_take_the_published_arguments() {
    for (name, tool) in &Toolbox::default().0 {
        let schema = &catalogue().get(name).unwrap().input_schema;
        let published: BTreeSet<&str> =
            schema["properties"].as_object().into_iter().flatten().map(|(name, _)| name.as_str()).collect();
        let mut taken: BTreeSet<&str> = tool.fields.iter().copied().collect();
        // One handler for the two names of this tool.
        match *name {
            "create_event" => assert!(taken.remove("source_id")),
            "create_pubsub_datasource" => assert!(taken.remove("event_id")),
            _ => {}
        }
        assert_eq!(taken, published, "{name}");
    }
}

#[test]
fn what_is_left_out_gets_its_default() {
    let entry = catalogue().get("create_event").unwrap();
    let object = |value: Value| -> Object { value.as_object().unwrap().clone() };
    let complete = entry.complete(object(json!({"event_id": "e", "name": "E", "topic": "t", "extra": 1}))).unwrap();
    assert_eq!(complete["description"], "");
    assert!(!complete.contains_key("extra"));
    let missing = entry.complete(object(json!({"event_id": "e"}))).unwrap_err();
    assert_eq!(missing.to_string(), "name: Field required");

    let entry = catalogue().get("set_runner_auto_update").unwrap();
    let complete = entry.complete(object(json!({"runner_id": "17", "enabled": "true"}))).unwrap();
    assert_eq!(json!(complete), json!({"runner_id": "17", "enabled": true}), "text is read where none is taken");
}

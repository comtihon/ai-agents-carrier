//! What clients are told about the tools: `tools.json`. Names, texts and
//! schemas are part of the interface; `tests/python/management_tools.py`
//! writes the file from the server they were first published by.

use std::collections::HashMap;
use std::sync::LazyLock;

use carrier_core::{json, Error, Object, Result, Value};
use serde::Deserialize;

#[cfg(test)]
use carrier_core::model::Permission;

#[derive(Debug, Deserialize)]
pub struct Entry {
    pub name: String,
    #[cfg(test)]
    pub permission: Permission,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(rename = "outputSchema")]
    pub output_schema: Value,
}

#[derive(Debug, Default, Deserialize)]
pub struct Catalogue {
    pub instructions: String,
    pub tools: Vec<Entry>,
    #[serde(skip)]
    by_name: HashMap<String, usize>,
}

static CATALOGUE: LazyLock<Catalogue> = LazyLock::new(|| {
    // The tests parse the same file, so that it cannot be shipped broken.
    let mut catalogue: Catalogue = serde_json::from_str(include_str!("tools.json")).unwrap_or_default();
    catalogue.by_name = catalogue.tools.iter().enumerate().map(|(index, tool)| (tool.name.clone(), index)).collect();
    catalogue
});

/// Everything there is to say about the tools.
pub fn catalogue() -> &'static Catalogue {
    &CATALOGUE
}

impl Catalogue {
    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.by_name.get(name).map(|index| &self.tools[*index])
    }
}

fn accepts(schema: &Value, kind: &str) -> bool {
    schema["type"] == kind || schema["anyOf"].as_array().is_some_and(|all| all.iter().any(|one| accepts(one, kind)))
}

impl Entry {
    /// `sent` with the defaults of what was left out. Models often send
    /// numbers, booleans and objects as text; where a parameter takes no text
    /// the text is read as JSON.
    pub fn complete(&self, mut sent: Object) -> Result<Object> {
        let mut arguments = Object::new();
        let required =
            |name: &str| self.input_schema["required"].as_array().is_some_and(|all| all.iter().any(|r| r == name));
        for (name, schema) in self.input_schema["properties"].as_object().into_iter().flatten() {
            let given = sent.swap_remove(name).filter(|value| !value.is_null() || accepts(schema, "null"));
            let value = match given {
                Some(Value::String(text)) if !accepts(schema, "string") => {
                    serde_json::from_str(&text).unwrap_or(Value::String(text))
                }
                Some(value) => value,
                None if required(name) => return Err(Error::Invalid(format!("{name}: Field required"))),
                None => schema.get("default").cloned().unwrap_or(json!(null)),
            };
            arguments.insert(name.clone(), value);
        }
        Ok(arguments)
    }
}

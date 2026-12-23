//! API descriptions as operations a person can pick from.
//!
//! OpenAPI and Swagger (JSON, YAML), GraphQL introspection results and GraphQL
//! schema files are told apart by their content. Nothing here does I/O.

mod graphql;
mod openapi;
mod refs;

use std::collections::BTreeSet;

use serde::Serialize;

use carrier_core::{Error, Object, Result, Value};

pub(crate) use self::graphql::INTROSPECTION_QUERY;
use crate::model::{OperationDefinition, ParamSpec};

/// What is filled into the editor unasked has to stay readable.
pub(crate) const MAX_DISCOVERED: usize = 40;
/// An import is a list to pick from.
pub(crate) const MAX_IMPORTED: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SpecKind {
    Openapi,
    Graphql,
}

/// Operations found in a description of an API.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Specification {
    pub kind: SpecKind,
    /// Where it came from, for people.
    pub source: String,
    pub base_url: Option<String>,
    pub operations: Vec<ImportedOperation>,
}

/// An operation as the editor takes it, before it is saved.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ImportedOperation {
    pub name: String,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variables: Option<Object>,
    pub params: Vec<ParamSpec>,
    pub response_schema: Option<Value>,
    pub mapping: Option<String>,
    pub summary: String,
}

impl ImportedOperation {
    /// The operation to store.
    pub fn definition(&self) -> OperationDefinition {
        OperationDefinition {
            path: self.path.clone(),
            query: self.query.clone(),
            variables: self.variables.clone(),
            params: self.params.clone(),
            response_schema: self.response_schema.as_ref().and_then(Value::as_object).cloned(),
            mapping: self.mapping.clone(),
            ..OperationDefinition::new(&self.name, &self.method)
        }
    }
}

/// Names already given out; a repeated one gets an underscore.
#[derive(Default)]
struct Names(BTreeSet<String>);

impl Names {
    fn unique(&mut self, mut name: String) -> String {
        while !self.0.insert(name.clone()) {
            name.push('_');
        }
        name
    }
}

fn summary(text: &str) -> String {
    text.trim().chars().take(300).collect()
}

/// JSON, else YAML; `None` when it is neither.
fn load(text: &str) -> Option<Value> {
    let parsed = if text.trim_start().starts_with(['{', '[']) { serde_json::from_str(text).ok() } else { None };
    parsed.or_else(|| serde_norway::from_str(text).ok()).filter(|v: &Value| v.is_object() || v.is_array())
}

/// Read a specification. An empty API is fine, a document that describes none
/// is [`Error::Invalid`].
pub(crate) fn parse(raw: &[u8], source: &str, limit: usize) -> Result<Specification> {
    let invalid = |why: &str| Error::Invalid(why.to_owned());
    let text = std::str::from_utf8(raw)
        .map_err(|_| invalid("Specification must be UTF-8 text (JSON, YAML or GraphQL SDL)"))?;
    if text.trim().is_empty() {
        return Err(invalid("Specification is empty"));
    }
    let specification =
        |kind, base_url, operations| Specification { kind, source: source.to_owned(), base_url, operations };
    let document = load(text).unwrap_or_default();
    let versioned = document.get("openapi").is_some() || document.get("swagger").is_some();
    if versioned && document.get("paths").is_some_and(Value::is_object) {
        let operations = openapi::operations(&document, limit);
        return Ok(specification(SpecKind::Openapi, openapi::base_url(&document), operations));
    }
    let schema = match graphql::Schema::of_introspection(&document) {
        None if graphql::looks_like_schema(text) => Some(graphql::Schema::parse(text)?),
        schema => schema,
    };
    if let Some(schema) = schema {
        return Ok(specification(SpecKind::Graphql, None, schema.operations(limit, true)));
    }
    Err(invalid(if versioned {
        "OpenAPI document has no 'paths' section"
    } else {
        "Unrecognised specification: expected an OpenAPI/Swagger document (JSON or YAML), a GraphQL introspection \
         result, or GraphQL SDL"
    }))
}

/// The operations an introspection answer describes; `None` when `answer` is
/// none. Mutations are left out unless asked for: a source prefilled with
/// operations that delete is a trap.
pub(crate) fn from_introspection(answer: &Value, url: &str, limit: usize, mutations: bool) -> Option<Specification> {
    let operations = graphql::Schema::of_introspection(answer)?.operations(limit, mutations);
    (!operations.is_empty()).then(|| Specification {
        kind: SpecKind::Graphql,
        source: format!("graphql introspection @ {url}"),
        base_url: Some(url.to_owned()),
        operations,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_why_a_document_is_no_specification() {
        for (raw, expected) in [
            (&b"  "[..], "Specification is empty"),
            (b"\xff\xfe", "must be UTF-8 text"),
            (b"hello: world", "Unrecognised specification"),
            (b"just words", "Unrecognised specification"),
            (b"{\"openapi\": \"3.0.0\"}", "has no 'paths' section"),
            (b"type Query { a: Missing }", "Invalid GraphQL SDL: Unknown type: 'Missing'."),
            (b"type Query { a: ", "Invalid GraphQL SDL"),
        ] {
            let error = parse(raw, "x", 10).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
        assert_eq!(parse(b"{\"swagger\": \"2.0\", \"paths\": {}}", "x", 10).unwrap().operations, []);
    }
}

use carrier_core::{json, Object, Value};

use super::refs::Refs;
use super::{summary, ImportedOperation, Names};
use crate::model::{ParamSpec, ParamType};

const METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

fn text<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or_default()
}

fn flag(value: &Value, field: &str) -> bool {
    value.get(field).and_then(Value::as_bool).unwrap_or(false)
}

/// Letters, digits and single underscores, in lower case.
fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars().filter(|c| !matches!(c, '{' | '}')) {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_owned()
}

fn param(name: &str, kind: &str, required: bool, description: &str) -> ParamSpec {
    let kind = match kind {
        "integer" | "number" => ParamType::Number,
        "boolean" => ParamType::Boolean,
        "array" => ParamType::Array,
        "object" => ParamType::Object,
        _ => ParamType::String,
    };
    ParamSpec { kind, required, description: description.to_owned(), ..ParamSpec::string(name.to_owned()) }
}

/// The address the document states. A server URL with a variable that has no
/// default is not usable.
pub(super) fn base_url(document: &Value) -> Option<String> {
    for server in document.get("servers").and_then(Value::as_array).into_iter().flatten() {
        let mut url = text(server, "url").to_owned();
        for (name, variable) in server.get("variables").and_then(Value::as_object).into_iter().flatten() {
            if let Some(default) = variable.get("default").and_then(Value::as_str) {
                url = url.replace(&format!("{{{name}}}"), default);
            }
        }
        if url.trim().is_empty() || url.contains('{') {
            continue;
        }
        let bare = url.trim_end_matches('/');
        return Some(if bare.is_empty() { "/".to_owned() } else { bare.to_owned() });
    }
    let host = text(document, "host");
    if host.is_empty() {
        return None;
    }
    let scheme = document.pointer("/schemes/0").and_then(Value::as_str).unwrap_or("https");
    Some(format!("{scheme}://{host}{}", text(document, "basePath")).trim_end_matches('/').to_owned())
}

/// Every path and method, up to `limit`.
pub(super) fn operations(document: &Value, limit: usize) -> Vec<ImportedOperation> {
    let reader = Reader { refs: Refs::new(document) };
    let mut names = Names::default();
    let mut found = Vec::new();
    for (path, methods) in document.get("paths").and_then(Value::as_object).into_iter().flatten() {
        let shared = reader.parameters(methods);
        for method in METHODS {
            let Some(spec) = methods.get(method).filter(|s| s.is_object()) else { continue };
            if found.len() == limit {
                return found;
            }
            found.push(reader.operation(path, method, spec, &shared, &mut names));
        }
    }
    found
}

struct Reader<'a> {
    refs: Refs<'a>,
}

impl<'a> Reader<'a> {
    fn parameters(&self, holder: &'a Value) -> Vec<Value> {
        let entries = holder.get("parameters").and_then(Value::as_array).into_iter().flatten();
        entries.map(|entry| self.refs.inline(entry)).filter(|p| !text(p, "name").is_empty()).collect()
    }

    fn operation(
        &self,
        raw_path: &str,
        method: &str,
        spec: &'a Value,
        shared: &[Value],
        names: &mut Names,
    ) -> ImportedOperation {
        let own = self.parameters(spec);
        // An operation may repeat a parameter of its path to change it.
        let same = |a: &Value, b: &Value| text(a, "name") == text(b, "name") && text(a, "in") == text(b, "in");
        let kept = shared.iter().filter(|s| !own.iter().any(|o| same(o, s)));
        let all: Vec<&Value> = kept.chain(&own).collect();
        let addressed: Vec<&Value> =
            all.iter().copied().filter(|p| matches!(text(p, "in"), "path" | "query")).collect();

        let mut params: Vec<ParamSpec> = addressed
            .iter()
            .map(|p| {
                let nested = p.get("schema").map(|s| text(s, "type")).unwrap_or_default();
                let kind = if nested.is_empty() { text(p, "type") } else { nested };
                param(text(p, "name"), kind, text(p, "in") == "path" || flag(p, "required"), text(p, "description"))
            })
            .collect();
        for extra in self.body_params(spec, &all) {
            if !params.iter().any(|p| p.name == extra.name) {
                params.push(extra);
            }
        }

        let mut path = raw_path.replace('{', "{params.");
        let query = addressed.iter().filter(|p| text(p, "in") == "query").map(|p| text(p, "name"));
        let query: Vec<String> = query.map(|name| format!("{name}={{params.{name}}}")).collect();
        if !query.is_empty() {
            path = format!("{path}?{}", query.join("&"));
        }

        let name = match slug(text(spec, "operationId")) {
            id if !id.is_empty() => id,
            _ => match slug(raw_path) {
                path if path.is_empty() => format!("{method}_root"),
                path => format!("{method}_{path}"),
            },
        };
        let about = Some(text(spec, "summary")).filter(|s| !s.is_empty()).unwrap_or(text(spec, "description"));
        ImportedOperation {
            name: names.unique(name),
            method: method.to_uppercase(),
            path: Some(path),
            query: None,
            variables: None,
            params,
            response_schema: self.response_schema(spec),
            mapping: None,
            summary: summary(about),
        }
    }

    /// Schema of the request body, and whether a body has to be sent.
    fn body(&self, spec: &'a Value, params: &[&Value]) -> Option<(Value, bool)> {
        if let Some(body) = spec.get("requestBody") {
            let body = self.refs.inline(body);
            let content = body.get("content").and_then(Value::as_object);
            if let Some(schema) = content.and_then(|c| json_schema(c).or_else(|| c.values().find_map(schema_of))) {
                return Some((schema.clone(), flag(&body, "required")));
            }
        }
        // Swagger 2 has the body among the parameters.
        let body = params.iter().find(|p| text(p, "in") == "body")?;
        Some((schema_of(body)?.clone(), flag(body, "required")))
    }

    /// The executor sends parameters no template mentions as the JSON body, so
    /// each property of the body is a parameter. A body that is no object
    /// becomes one.
    fn body_params(&self, spec: &'a Value, params: &[&Value]) -> Vec<ParamSpec> {
        let Some((schema, body_required)) = self.body(spec, params) else { return Vec::new() };
        if let Some(properties) = schema.get("properties").and_then(Value::as_object).filter(|p| !p.is_empty()) {
            let required = schema.get("required").and_then(Value::as_array).cloned().unwrap_or_default();
            let property = |(name, about): (&String, &Value)| {
                param(name, text(about, "type"), required.contains(&json!(name)), text(about, "description"))
            };
            return properties.iter().map(property).collect();
        }
        let composed = ["oneOf", "allOf", "anyOf"].iter().any(|key| schema.get(key).is_some());
        let kind = match text(&schema, "type") {
            "" if composed => "object",
            "" => return Vec::new(),
            kind => kind,
        };
        let about = Some(text(&schema, "description")).filter(|d| !d.is_empty()).unwrap_or("request body");
        vec![param("body", kind, body_required, about)]
    }

    fn response_schema(&self, spec: &'a Value) -> Option<Value> {
        let responses = spec.get("responses")?;
        ["200", "201", "2XX", "default"].iter().find_map(|status| {
            let response = self.refs.inline(responses.get(status)?);
            let content = response.get("content").and_then(Value::as_object);
            content.and_then(json_schema).or_else(|| schema_of(&response)).cloned()
        })
    }
}

fn schema_of(entry: &Value) -> Option<&Value> {
    entry.get("schema").filter(|s| s.is_object())
}

/// Schema of the JSON media type.
fn json_schema(content: &Object) -> Option<&Value> {
    let json = content.iter().filter(|(media, _)| *media == "application/json" || media.ends_with("+json"));
    json.map(|(_, entry)| entry).find_map(schema_of)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PETS: &str = r##"
openapi: 3.0.1
servers:
  - url: "https://{region}.pets.example/v1/"
    variables: {region: {default: eu}}
paths:
  /pets/{petId}:
    parameters:
      - {name: petId, in: path, schema: {type: integer}}
    get:
      operationId: getPet
      summary: One pet
      parameters:
        - {name: "page[size]", in: query, schema: {type: integer}, description: how many}
        - {name: X-Trace, in: header, schema: {type: string}}
      responses:
        200:
          content:
            application/json: {schema: {$ref: "#/components/schemas/Pet"}}
    delete: {responses: {}}
  /pets:
    post:
      requestBody:
        required: true
        content:
          application/json: {schema: {$ref: "#/components/schemas/Pet"}}
components:
  schemas:
    Pet:
      type: object
      required: [name]
      properties:
        name: {type: string, description: its name}
        tags: {type: array, items: {type: string}}
        parent: {$ref: "#/components/schemas/Pet"}
"##;

    #[test]
    fn maps_openapi_3() {
        let spec = super::super::parse(PETS.as_bytes(), "pets.yaml", 100).unwrap();
        assert_eq!(spec.base_url.as_deref(), Some("https://eu.pets.example/v1"));
        let found = json!(spec.operations);
        let names: Value = found.as_array().unwrap().iter().map(|op| op["name"].clone()).collect();
        assert_eq!(names, json!(["getpet", "delete_pets_petid", "post_pets"]), "in the order of the document");
        assert_eq!(found[0]["path"], "/pets/{params.petId}?page[size]={params.page[size]}");
        assert_eq!(found[0]["summary"], "One pet");
        assert_eq!(found[0]["params"].as_array().unwrap().len(), 2);
        assert_eq!(found[0]["params"][0]["required"], true);
        let parent = &found[0]["response_schema"]["properties"]["parent"];
        assert_eq!(parent, &json!({"type": "object", "description": "recursive reference to Pet"}));
        assert_eq!(
            found[2]["params"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| json!([p["name"], p["type"], p["required"]]))
                .collect::<Value>(),
            json!([["name", "string", true], ["tags", "array", false], ["parent", "object", false]])
        );
        assert_eq!(super::super::parse(PETS.as_bytes(), "x", 2).unwrap().operations.len(), 2);
    }

    #[test]
    fn maps_swagger_2() {
        let document = json!({
            "swagger": "2.0", "host": "api.example", "basePath": "/v2/", "schemes": ["http"],
            "paths": {"/": {"get": {"responses": {"200": {"schema": {"type": "array"}}}}},
                "/x": {"post": {"parameters": [
                    {"name": "q", "in": "query", "type": "boolean", "required": true},
                    {"name": "payload", "in": "body", "required": true, "schema": {"type": "array"}},
                ]}}},
        });
        assert_eq!(base_url(&document).as_deref(), Some("http://api.example/v2"));
        let found = json!(operations(&document, 10));
        assert_eq!(found[0]["name"], "get_root");
        assert_eq!(found[0]["response_schema"], json!({"type": "array"}));
        assert_eq!(found[1]["path"], "/x?q={params.q}");
        let params: Value = found[1]["params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| json!([p["name"], p["type"], p["required"]]))
            .collect();
        assert_eq!(params, json!([["q", "boolean", true], ["body", "array", true]]));
    }

    #[test]
    fn shared_types_do_not_explode() {
        // Each type refers to the next one eight times: 8^10 when written out.
        let mut schemas = Object::new();
        for level in 0..10 {
            let next = json!({"$ref": format!("#/s/T{}", level + 1)});
            let properties: Object = (0..8).map(|n| (format!("p{n}"), next.clone())).collect();
            schemas.insert(format!("T{level}"), json!({"type": "object", "properties": properties}));
        }
        schemas.insert("T10".into(), json!({"type": "string"}));
        let document = json!({ "s": schemas });
        let written = Refs::new(&document).inline(&document["s"]["T0"]);
        assert!(written.to_string().len() < 2_000_000);
    }
}

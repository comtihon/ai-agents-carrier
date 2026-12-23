//! References inside operation templates: `{params.x}` and `{operation.path}`,
//! where the path is a JMESPath expression.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::{Error, Object, Result, Value};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

use crate::model::OperationDefinition;
use crate::text::{plain, py_repr};

/// Head of a reference to the caller's inputs.
pub(crate) const PARAMS: &str = "params";

/// One `{head.path}` placeholder.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Reference {
    pub head: String,
    pub path: String,
}

impl Reference {
    /// Whether this is `{params.<name>}` or a path into that parameter.
    pub fn uses_param(&self, name: &str) -> bool {
        self.head == PARAMS && (self.path == name || self.path.split(['.', '[']).next().unwrap_or_default() == name)
    }

    /// Last segment of the path, which names a fan-out element.
    pub fn leaf(&self) -> &str {
        let last = self.path.rsplit('.').next().unwrap_or_default();
        match last.split('[').next() {
            Some(name) if !name.is_empty() => name,
            _ => &self.path,
        }
    }
}

enum Piece<'a> {
    Text(&'a str),
    Reference { source: &'a str, reference: Reference },
}

/// Parse the inside of braces: a name, a dot, anything without braces.
fn parse_reference(inside: &str) -> Option<Reference> {
    let (head, path) = inside.split_once('.')?;
    let named = head.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && head.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    (named && !path.is_empty()).then(|| Reference { head: head.to_owned(), path: path.to_owned() })
}

fn pieces(text: &str) -> Vec<Piece<'_>> {
    let mut found = Vec::new();
    let (mut plain_from, mut open) = (0, None);
    for (at, c) in text.char_indices() {
        match (c, open) {
            ('{', _) => open = Some(at),
            ('}', Some(start)) => {
                if let Some(reference) = parse_reference(&text[start + 1..at]) {
                    if plain_from < start {
                        found.push(Piece::Text(&text[plain_from..start]));
                    }
                    found.push(Piece::Reference { source: &text[start..=at], reference });
                    plain_from = at + 1;
                }
                open = None;
            }
            _ => {}
        }
    }
    if plain_from < text.len() {
        found.push(Piece::Text(&text[plain_from..]));
    }
    found
}

fn collect_text(text: &str, into: &mut BTreeSet<Reference>) {
    into.extend(pieces(text).into_iter().filter_map(|piece| match piece {
        Piece::Reference { reference, .. } => Some(reference),
        Piece::Text(_) => None,
    }));
}

fn collect(value: &Value, into: &mut BTreeSet<Reference>) {
    match value {
        Value::String(text) => collect_text(text, into),
        Value::Array(items) => items.iter().for_each(|item| collect(item, into)),
        Value::Object(fields) => {
            for (key, value) in fields {
                collect_text(key, into);
                collect(value, into);
            }
        }
        _ => {}
    }
}

/// Every reference the templated fields of an operation make.
pub(crate) fn references(op: &OperationDefinition) -> BTreeSet<Reference> {
    let mut found = BTreeSet::new();
    for text in [&op.path, &op.query].into_iter().flatten() {
        collect_text(text, &mut found);
    }
    for value in op.variables.iter().flat_map(Object::values) {
        collect(value, &mut found);
    }
    for (key, value) in op.query_params.iter().flatten() {
        collect_text(key, &mut found);
        collect_text(value, &mut found);
    }
    found
}

/// JMESPath lookup; a bad expression or a missing field is null.
pub(crate) fn search(expression: &str, data: &Value) -> Value {
    let found = jmespath::compile(expression).and_then(|compiled| compiled.search(data));
    found.ok().and_then(|value| serde_json::to_value(&*value).ok()).unwrap_or(Value::Null)
}

/// Nothing structural survives: `/`, `?` and `#` included.
const PATH_VALUE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

/// What references resolve against during one call.
#[derive(Debug, Clone, Default)]
pub(crate) struct Scope {
    pub params: Value,
    /// Results of upstream operations; the element, for the fanned-out one.
    pub upstream: BTreeMap<String, Value>,
}

impl Scope {
    pub fn new(params: Object) -> Self {
        Self { params: Value::Object(params), upstream: BTreeMap::new() }
    }

    pub fn param(&self, name: &str) -> Option<&Value> {
        self.params.get(name).filter(|v| !v.is_null())
    }

    pub fn resolve(&self, reference: &Reference) -> Value {
        if reference.head == PARAMS {
            // `page[size]` and `api-version` are parameter names before they
            // are expressions.
            let named = self.params.get(&reference.path);
            return named.cloned().unwrap_or_else(|| search(&reference.path, &self.params));
        }
        self.upstream.get(&reference.head).map_or(Value::Null, |data| search(&reference.path, data))
    }

    /// Render one string. A string that is a single placeholder keeps the type
    /// of its value.
    pub fn render_text(&self, text: &str) -> Value {
        if let [Piece::Reference { reference, .. }] = &pieces(text.trim())[..] {
            return self.resolve(reference);
        }
        let rendered = pieces(text).into_iter().map(|piece| match piece {
            Piece::Text(text) => text.to_owned(),
            Piece::Reference { reference, .. } => match self.resolve(&reference) {
                Value::Null => String::new(),
                value => plain(&value),
            },
        });
        Value::String(rendered.collect())
    }

    /// Render every string inside `value`; keys are left alone.
    pub fn render(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => self.render_text(text),
            Value::Array(items) => items.iter().map(|item| self.render(item)).collect(),
            Value::Object(fields) => {
                Value::Object(fields.iter().map(|(key, value)| (key.clone(), self.render(value))).collect())
            }
            other => other.clone(),
        }
    }

    /// Render a URL path. Every value is percent-encoded and may not contain a
    /// `.` or `..` segment: otherwise a value could redirect the request to
    /// another resource of the same API, and granting single operations would
    /// mean nothing.
    pub fn render_path(&self, op: &OperationDefinition) -> Result<String> {
        let mut out = String::new();
        for piece in pieces(op.path.as_deref().unwrap_or_default()) {
            match piece {
                Piece::Text(text) => out.push_str(text),
                Piece::Reference { source, reference } => {
                    let text = match self.resolve(&reference) {
                        Value::Null => continue,
                        value => plain(&value),
                    };
                    if text.split(['/', '\\']).any(|segment| matches!(segment.trim(), "." | "..")) {
                        return Err(Error::Invalid(format!(
                            "Operation '{}': path placeholder '{source}' resolved to {}, which contains a \
                             path-traversal segment; a path parameter may not escape its operation",
                            op.name,
                            py_repr(&text)
                        )));
                    }
                    out.extend(utf8_percent_encode(&text, PATH_VALUE));
                }
            }
        }
        Ok(out)
    }
}

/// Set `a.b.c` inside nested objects, creating or replacing the levels on the way.
pub(crate) fn set_path(target: &mut Object, path: &str, value: Value) {
    match path.split_once('.') {
        None => {
            target.insert(path.to_owned(), value);
        }
        Some((head, rest)) => {
            let level = target.entry(head).or_insert_with(|| Value::Object(Object::new()));
            if !level.is_object() {
                *level = Value::Object(Object::new());
            }
            if let Value::Object(level) = level {
                set_path(level, rest, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn scope(params: Value) -> Scope {
        let Value::Object(params) = params else { panic!("object expected") };
        Scope::new(params)
    }

    fn path(template: &str, params: Value) -> Result<String> {
        let mut op = OperationDefinition::new("get_file", "GET");
        op.path = Some(template.into());
        scope(params).render_path(&op)
    }

    #[test]
    fn a_path_value_cannot_leave_its_segment() {
        for (value, expected) in [
            (json!("acme"), "/p/acme/files"),
            (json!("a/b"), "/p/a%2Fb/files"),
            (json!("x?role=all#f"), "/p/x%3Frole%3Dall%23f/files"),
            (json!("%2e%2e"), "/p/%252e%252e/files"),
            (json!("v1.2-rc_3~x"), "/p/v1.2-rc_3~x/files"),
            (json!("Zoë K"), "/p/Zo%C3%AB%20K/files"),
            (json!(7), "/p/7/files"),
            (json!(null), "/p//files"),
        ] {
            assert_eq!(path("/p/{params.id}/files", json!({"id": value})).unwrap(), expected);
        }
        for bad in ["..", ".", "../x", "1/../../admin", "a\\..\\b", " .. ", "a/.."] {
            let error = path("/p/{params.id}/files", json!({"id": bad})).unwrap_err().to_string();
            assert!(error.contains("path-traversal"), "{bad}: {error}");
            assert!(error.contains("get_file") && error.contains("{params.id}"), "{error}");
        }
        assert_eq!(path("{params.id}", json!({"id": "a/b"})).unwrap(), "a%2Fb");
    }

    #[test]
    fn rendering_keeps_native_types_of_whole_placeholders() {
        let mut scope = scope(json!({"n": 5, "ids": [1, 2], "o": {"a": {"b": "x"}}}));
        scope.upstream.insert("get_user".into(), json!({"items": [{"id": 1}, {"id": 2}]}));
        let rendered = scope.render(&json!({
            "n": "{params.n}", "s": "n={params.n}!", "ids": " {params.ids} ", "deep": ["{params.o.a.b}"],
            "up": "{get_user.items[].id}", "gone": "{params.none}", "text": "<{params.none}>", "raw": "{ query { a } }",
        }));
        assert_eq!(
            rendered,
            json!({
                "n": 5, "s": "n=5!", "ids": [1, 2], "deep": ["x"], "up": [1, 2], "gone": null, "text": "<>",
                "raw": "{ query { a } }",
            })
        );
    }

    #[test]
    fn finds_references_in_every_templated_field() {
        let op: OperationDefinition = serde_json::from_value(json!({
            "name": "x", "path": "/{params.owner}/{list_repos.items[].name}", "query": "query { a(id: {params.id}) }",
            "variables": {"{params.key}": [{"v": "{other.v}"}]}, "query_params": {"q": "{params.q.sub}"},
        }))
        .unwrap();
        let found: Vec<String> = references(&op).into_iter().map(|r| format!("{}|{}", r.head, r.path)).collect();
        // Keys of `variables` are not rendered, so only its values count.
        assert_eq!(found, ["list_repos|items[].name", "other|v", "params|id", "params|owner", "params|q.sub"]);
        let leaf = |path: &str| Reference { head: "a".into(), path: path.into() }.leaf().to_owned();
        assert_eq!((leaf("items[].name"), leaf("ids[0]"), leaf("[0]")), ("name".into(), "ids".into(), "[0]".into()));
    }

    #[test]
    fn set_path_reaches_nested_fields() {
        let mut target = Object::new();
        set_path(&mut target, "a", json!(1));
        set_path(&mut target, "pagination.skip", json!(10));
        set_path(&mut target, "pagination.limit", json!(5));
        set_path(&mut target, "a.b", json!(2));
        assert_eq!(Value::Object(target), json!({"a": {"b": 2}, "pagination": {"skip": 10, "limit": 5}}));
    }
}

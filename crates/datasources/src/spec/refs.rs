use carrier_core::{json, Object, Value};

const MAX_DEPTH: usize = 12;
/// Values one schema may expand to. Types that share types multiply when every
/// reference is written out.
const MAX_VALUES: usize = 20_000;

/// Writes out the `$ref`s of a document, so a stored schema means something
/// without it.
pub(super) struct Refs<'a> {
    document: &'a Value,
}

struct Walk<'a> {
    document: &'a Value,
    open: Vec<&'a str>,
    left: usize,
}

impl<'a> Refs<'a> {
    pub fn new(document: &'a Value) -> Self {
        Self { document }
    }

    pub fn inline(&self, node: &'a Value) -> Value {
        Walk { document: self.document, open: Vec::new(), left: MAX_VALUES }.inline(node, 0)
    }
}

/// A local JSON pointer; other documents are not fetched.
fn find<'a>(document: &'a Value, reference: &str) -> Option<&'a Value> {
    document.pointer(reference.strip_prefix('#')?)
}

impl<'a> Walk<'a> {
    fn inline(&mut self, node: &'a Value, depth: usize) -> Value {
        if depth > MAX_DEPTH {
            return node.clone();
        }
        if self.left == 0 {
            return json!({ "type": "object" });
        }
        self.left -= 1;
        match node {
            Value::Array(items) => items.iter().map(|item| self.inline(item, depth + 1)).collect(),
            Value::Object(fields) => match fields.get("$ref").and_then(Value::as_str) {
                Some(reference) => self.follow(reference, fields, depth),
                None => Value::Object(self.fields(fields, depth)),
            },
            other => other.clone(),
        }
    }

    fn fields(&mut self, fields: &'a Object, depth: usize) -> Object {
        let kept = fields.iter().filter(|(key, value)| !(key.as_str() == "$ref" && value.is_string()));
        kept.map(|(key, value)| (key.clone(), self.inline(value, depth + 1))).collect()
    }

    /// Keys next to a `$ref` (a description) win over the target's. A type
    /// inside itself ends as an open object.
    fn follow(&mut self, reference: &'a str, fields: &'a Object, depth: usize) -> Value {
        let beside = self.fields(fields, depth);
        if self.open.contains(&reference) {
            let name = reference.rsplit('/').next().unwrap_or_default();
            let mut open = Object::from_iter([
                ("type".to_owned(), json!("object")),
                ("description".to_owned(), json!(format!("recursive reference to {name}"))),
            ]);
            open.extend(beside);
            return Value::Object(open);
        }
        let Some(target) = find(self.document, reference) else {
            return if beside.is_empty() { json!({ "type": "object" }) } else { Value::Object(beside) };
        };
        self.open.push(reference);
        let mut resolved = self.inline(target, depth + 1);
        self.open.pop();
        if let Value::Object(resolved) = &mut resolved {
            resolved.extend(beside);
        }
        resolved
    }
}

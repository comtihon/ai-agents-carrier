//! Which state keys a step reads, judged by its definition.
//!
//! Over-inclusive on purpose: every identifier in a field that can hold a
//! template, path or condition counts. Resolving a key the step did not need
//! costs one read; missing one would hand a template a reference.

use std::collections::BTreeSet;

use carrier_core::model::DataRef;
use carrier_core::step::Step;
use carrier_core::{json, Object, Value};

use super::reference::{encode, kind_of, preview_of, OutputRef};

/// Fields that name steps or describe layout, never state. An output key
/// defaults to the step id, so `next: fetch` would otherwise read `fetch`.
const STRUCTURAL: [&str; 14] = [
    "name",
    "description",
    "targets",
    "position",
    "ui",
    "layout",
    "sandbox",
    "sandbox_runtime",
    "sandbox_image",
    "workspace",
    "timeout_seconds",
    "max_loops",
    "result_mode",
    "limit",
];

const SNAPSHOT_KEYS: usize = 30;
const SNAPSHOT_VALUE_BYTES: usize = 1024;

/// The state keys something reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reads {
    /// It runs code that may look at anything.
    All,
    Keys(BTreeSet<String>),
}

impl Reads {
    pub fn contains(&self, key: &str) -> bool {
        match self {
            Self::All => true,
            Self::Keys(keys) => keys.contains(key),
        }
    }
}

fn identifiers<'a>(text: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .map(|word| word.trim_start_matches(|c: char| c.is_ascii_digit()))
        .filter(|word| !word.is_empty())
}

fn collect(value: &Value, into: &mut BTreeSet<String>) {
    match value {
        Value::String(text) => into.extend(identifiers(text).map(str::to_owned)),
        Value::Array(items) => items.iter().for_each(|item| collect(item, into)),
        Value::Object(fields) => {
            fields
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "next" | "targets"))
                .for_each(|(_, v)| collect(v, into));
        }
        _ => {}
    }
}

/// The identifiers in the definition of `step`.
pub fn named_keys(step: &Step) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for (field, value) in &step.config {
        if !STRUCTURAL.contains(&field.as_str()) {
            collect(value, &mut keys);
        }
    }
    let conditions = step.routes.iter().flatten().filter_map(|r| r.when.as_deref()).chain(step.when.as_deref());
    keys.extend(conditions.flat_map(identifiers).map(str::to_owned));
    keys
}

fn compact(value: &Value) -> Value {
    if OutputRef::of(value).is_some() {
        return value.clone();
    }
    if let Some(data) = DataRef::of(value) {
        return json!({
            "__stream__": 1, "id": data.id, "shape": data.shape, "items": data.items, "bytes": data.bytes,
            "truncated": data.truncated, "source_id": data.source_id, "operation": data.operation,
        });
    }
    let text = encode(value);
    if text.len() <= SNAPSHOT_VALUE_BYTES {
        return value.clone();
    }
    json!({ "__truncated__": true, "kind": kind_of(value), "bytes": text.len(), "preview": preview_of(&text) })
}

/// What the run document records as the input of `step`: the state keys it
/// names, each compacted. Never the whole state, which would make the document
/// grow with steps times state.
pub fn input_snapshot(step: &Step, state: &Object) -> Object {
    let named = named_keys(step);
    let keys: Vec<&String> = state.keys().filter(|k| named.contains(*k) && !k.starts_with("__")).collect();
    let (shown, more) = keys.split_at(keys.len().min(SNAPSHOT_KEYS));
    let mut snapshot: Object = shown.iter().filter_map(|k| Some(((*k).clone(), compact(state.get(*k)?)))).collect();
    if !more.is_empty() {
        snapshot.insert("__more_keys__".into(), json!(more));
    }
    snapshot
}

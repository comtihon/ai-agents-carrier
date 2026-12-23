use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{json, Object, Value};

/// Whether a stored result can be iterated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataShape {
    /// One record per line.
    #[default]
    List,
    /// One JSON document on one line.
    Value,
}

const fn version() -> u32 {
    1
}

/// Reference to a data source result. The records are in the blob store; this
/// small object is what enters run state and checkpoints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DataRef {
    /// Marks the object as a reference; see [`DataRef::of`].
    #[serde(rename = "__stream__", default = "version")]
    pub version: u32,
    pub id: String,
    #[serde(default)]
    pub shape: DataShape,
    /// Records for a list; 1 for a document.
    #[serde(default)]
    pub items: u64,
    /// Size of the stored JSON lines.
    #[serde(default)]
    pub bytes: u64,
    /// The fetch stopped at a limit: this is a prefix, not the whole answer.
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub source_id: String,
    #[serde(default)]
    pub operation: String,
    /// The first few records, size-capped.
    #[serde(default)]
    pub preview: Vec<Value>,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
}

impl DataRef {
    /// The reference `value` holds; `None` when it is ordinary data.
    pub fn of(value: &Value) -> Option<Self> {
        let marked = value.get("__stream__")?.as_u64()? > 0 && value.get("id").is_some();
        marked.then(|| Self::deserialize(value).ok()).flatten()
    }

    /// The references a run state holds, by state key (top level only).
    pub fn all_in(state: &Object) -> Vec<(&str, Self)> {
        state.iter().filter_map(|(key, value)| Some((key.as_str(), Self::of(value)?))).collect()
    }

    /// The form stored in run state.
    pub fn to_state(&self) -> Value {
        json!(self)
    }

    /// What a template shows in place of the records.
    pub fn summary(&self) -> String {
        let what = match self.shape {
            DataShape::List => format!("{} items", self.items),
            DataShape::Value => "1 document".to_owned(),
        };
        let origin = format!("{}.{}", self.source_id, self.operation);
        let origin = match origin.trim_matches('.') {
            "" => String::new(),
            origin => format!(" from {origin}"),
        };
        let tail = if self.truncated { ", truncated (incomplete)" } else { "" };
        format!(
            "<data stream{origin}: {what}, {}{tail}; not inlined — read it in chunks>",
            human_bytes(self.bytes)
        )
    }
}

fn human_bytes(count: u64) -> String {
    if count < 1024 {
        return format!("{count} B");
    }
    let mut value = count as f64 / 1024.0;
    let mut unit = "KiB";
    for next in ["MiB", "GiB"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    format!("{value:.1} {unit}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_stored_form_and_nothing_else() {
        let stored = json!({
            "__stream__": 1, "id": "ds_1", "shape": "list", "items": 3, "bytes": 2048, "truncated": true,
            "source_id": "crm", "operation": "list", "preview": [{"a": 1}], "created_at": "2026-12-01T10:00:00.123456Z",
        });
        let reference = DataRef::of(&stored).unwrap();
        assert_eq!(reference.items, 3);
        assert_eq!(reference.to_state(), stored);
        assert_eq!(
            reference.summary(),
            "<data stream from crm.list: 3 items, 2.0 KiB, truncated (incomplete); not inlined — read it in chunks>"
        );
        assert_eq!(DataRef::of(&json!({"id": "ds_1"})), None);
        assert_eq!(DataRef::of(&json!([1])), None);
    }
}

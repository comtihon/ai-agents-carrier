//! The reference that stands for a stored step output, and the file it names.
//!
//! Both formats are shared with existing runs and with clients that show them.

use carrier_core::interrupt::APPROVAL_HISTORY;
use carrier_core::model::DataRef;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, SecondsFormat, Utc};
use ring::digest;
use serde::{Deserialize, Serialize};
use serde_json::ser::Formatter;

const PREVIEW_CHARS: usize = 200;
const SEGMENT_CHARS: usize = 120;
const FENCE_OPEN: &str = "```json\n";
const FENCE_CLOSE: &str = "\n```";

/// Points at one value inside a stored step output file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputRef {
    #[serde(rename = "__ref__")]
    marker: bool,
    #[serde(default)]
    pub uri: String,
    /// The file's key in the blob store.
    pub key: String,
    /// The state key the value was written under.
    pub field: String,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub sha256: String,
    /// `null`, `bool`, `number`, `str`, `list` or `dict`.
    #[serde(default)]
    pub kind: String,
    /// The start of the value's JSON text.
    #[serde(default)]
    pub preview: String,
    /// Length of a list or object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<u64>,
}

impl OutputRef {
    pub(crate) fn new(uri: &str, key: &str, field: &str, value: &Value, text: &str) -> Self {
        Self {
            marker: true,
            uri: uri.to_owned(),
            key: key.to_owned(),
            field: field.to_owned(),
            bytes: text.len() as u64,
            sha256: hex(digest::digest(&digest::SHA256, text.as_bytes()).as_ref()),
            kind: kind_of(value).to_owned(),
            preview: preview_of(text),
            items: match value {
                Value::Array(items) => Some(items.len() as u64),
                Value::Object(fields) => Some(fields.len() as u64),
                _ => None,
            },
        }
    }

    /// The reference `value` is; `None` for ordinary data.
    pub fn of(value: &Value) -> Option<Self> {
        if value.get("__ref__") != Some(&Value::Bool(true)) {
            return None;
        }
        Self::deserialize(value).ok()
    }

    /// The form kept in state.
    pub fn to_state(&self) -> Value {
        json!(self)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn preview_of(text: &str) -> String {
    text.chars().take(PREVIEW_CHARS).collect()
}

pub(super) fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Whether a key of a step's update is an output to store. Bookkeeping keys,
/// the run's own `error` and `request`, and values that already are references
/// stay as they are, and so do approvals, which are appended to in state.
pub(super) fn offloadable(key: &str, value: &Value) -> bool {
    !key.starts_with('_')
        && !matches!(key, "error" | "request" | APPROVAL_HISTORY)
        && OutputRef::of(value).is_none()
        && DataRef::of(value).is_none()
}

/// JSON with a space after `,` and `:`; sizes and hashes of existing
/// references were computed over this form.
struct Spaced;

impl Formatter for Spaced {
    fn begin_array_value<W: ?Sized + std::io::Write>(&mut self, writer: &mut W, first: bool) -> std::io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + std::io::Write>(&mut self, writer: &mut W, first: bool) -> std::io::Result<()> {
        self.begin_array_value(writer, first)
    }

    fn begin_object_value<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        writer.write_all(b": ")
    }
}

pub(super) fn encode(value: &Value) -> String {
    let mut out = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, Spaced);
    // Writing a `Value` into memory has no way to fail.
    let _ = value.serialize(&mut serializer);
    String::from_utf8(out).unwrap_or_default()
}

fn segment(text: &str) -> String {
    let safe = |c: char| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' };
    let cleaned: String = text.chars().map(safe).collect();
    match cleaned.trim_matches('.') {
        "" => "x".to_owned(),
        cleaned => cleaned.chars().take(SEGMENT_CHARS).collect(),
    }
}

/// Everything stored for a run is under this prefix.
pub(super) fn run_prefix(run_id: &str) -> String {
    format!("runs/{}/", segment(run_id))
}

/// `runs/<run>/<step>[-<n>]-<hash>.md`; the first visit has no number. Visits
/// are counted anew after a retry while state still refers to earlier files,
/// so the content is part of the name: a file is never replaced by another.
pub(super) fn object_key(origin: Origin<'_>, values: &Object) -> String {
    let visit = if origin.visit > 1 { format!("-{}", origin.visit) } else { String::new() };
    let text = values.iter().map(|(key, value)| format!("{key}={}\n", encode(value))).collect::<String>();
    let hash = hex(&digest::digest(&digest::SHA256, text.as_bytes()).as_ref()[..6]);
    format!("{}{}{visit}-{hash}.md", run_prefix(origin.run_id), segment(origin.step_id))
}

/// Which execution of which step a file belongs to.
#[derive(Debug, Clone, Copy)]
pub struct Origin<'a> {
    pub run_id: &'a str,
    pub step_id: &'a str,
    pub step_type: &'a str,
    pub visit: u32,
}

/// A short header for people, then every value in one fenced JSON block.
pub(super) fn render(origin: Origin<'_>, values: &Object, written_at: DateTime<Utc>) -> String {
    let Origin { run_id, step_id, step_type, visit } = origin;
    let keys: Vec<String> = values.keys().map(|k| format!("`{k}`")).collect();
    let body = serde_json::to_string_pretty(values).unwrap_or_default();
    format!(
        "# Step output: {step_id}\n\n- step: `{step_id}`\n- type: `{step_type}`\n- run: `{run_id}`\n\
         - iteration: {visit}\n- written_at: {}\n- keys: {}\n\n{FENCE_OPEN}{body}{FENCE_CLOSE}\n",
        written_at.to_rfc3339_opts(SecondsFormat::Secs, false),
        keys.join(", "),
    )
}

/// The values [`render`] stored. The block is the last thing in the file, so a
/// value containing three backticks cannot end it early.
pub(super) fn parse(text: &str) -> Result<Object> {
    let broken = |what: &str| Error::Internal(format!("stored step output {what}"));
    let start = text.find(FENCE_OPEN).map(|at| at + FENCE_OPEN.len());
    let block = start.and_then(|start| text.get(start..text.rfind(FENCE_CLOSE)?));
    let block = block.ok_or_else(|| broken("has no ```json block"))?;
    match serde_json::from_str(block) {
        Ok(Value::Object(values)) => Ok(values),
        Ok(_) => Err(broken("is not a mapping")),
        Err(e) => Err(broken(&format!("is not valid JSON: {e}"))),
    }
}

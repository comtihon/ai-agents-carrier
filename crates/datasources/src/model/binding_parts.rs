use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use carrier_core::{json, Error, Object, Result, Value};

/// Head of a value filled in by the generated transform instead of the caller.
pub const COMPUTE_PATH_PREFIX: &str = "compute.";

const fn one() -> i64 {
    1
}

/// `{"literal": <value>}` or `{"from": "<path>"}`: the tag keeps a literal
/// from ever being parsed, so braces and dots in it mean nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum TaggedValue {
    Literal(Value),
    /// A workflow state path, or `compute.<column>`.
    From(String),
}

impl TaggedValue {
    /// The path of a `from` value.
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::From(path) => Some(path),
            Self::Literal(_) => None,
        }
    }

    /// The column of a `compute.<column>` value.
    pub fn compute_field(&self) -> Option<&str> {
        self.path()?.strip_prefix(COMPUTE_PATH_PREFIX).filter(|f| !f.is_empty())
    }

    /// The value, looking a path up in `inputs`, which is keyed by path.
    pub fn resolve(&self, inputs: &Object) -> Result<Value> {
        match self {
            Self::Literal(value) => Ok(value.clone()),
            Self::From(path) => inputs.get(path).cloned().ok_or_else(|| {
                Error::Invalid(format!(
                    "no value was supplied for '{path}', which this binding reads from workflow state"
                ))
            }),
        }
    }
}

impl Serialize for TaggedValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Literal(value) => json!({ "literal": value }),
            Self::From(path) => json!({ "from": path }),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TaggedValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let mut fields = Object::deserialize(deserializer)?;
        let literal = fields.remove("literal");
        let from = match fields.remove("from") {
            None | Some(Value::Null) => None,
            Some(Value::String(path)) => Some(path).filter(|p| !p.is_empty()),
            Some(_) => return Err(D::Error::custom("'from' must be a string")),
        };
        if let Some(extra) = fields.keys().next() {
            return Err(D::Error::custom(format!("unknown field '{extra}' in a value")));
        }
        match (literal, from) {
            (Some(_), Some(_)) => Err(D::Error::custom("a value carries either 'from' or 'literal', not both")),
            (Some(value), None) => Ok(Self::Literal(value)),
            (None, Some(path)) => Ok(Self::From(path)),
            (None, None) => Err(D::Error::custom(
                "a value must be {\"literal\": <value>} or {\"from\": \"state.<path>\"}",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SheetProvider {
    #[default]
    GoogleSheets,
}

/// Which tab of which spreadsheet.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SheetDocument {
    #[serde(default)]
    pub provider: SheetProvider,
    pub file_id: String,
    #[serde(default)]
    pub name: String,
    /// Tab title: what ranges are written with.
    #[serde(default)]
    pub sheet: String,
    /// Tab identity: it survives a rename.
    #[serde(default)]
    pub sheet_id: Option<i64>,
}

/// The header row the binding was authored against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SheetSchema {
    /// 1-based; data starts on the next row.
    #[serde(default = "one")]
    pub header_row: i64,
    #[serde(default)]
    pub headers: Vec<String>,
    /// Checked before every read and write: a changed header row makes every
    /// column position suspect, so the call fails instead of guessing.
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub probed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterOp {
    #[default]
    Eq,
    Ne,
    Lt,
    Lte,
    Gt,
    Gte,
    In,
    Contains,
}

/// One comparison against a column.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterClause {
    pub column: String,
    #[serde(default)]
    pub op: FilterOp,
    pub value: TaggedValue,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Junction {
    #[default]
    And,
    Or,
}

/// A comparison or a nested group; a group is recognised by its `clauses`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Clause {
    One(FilterClause),
    Group(FilterGroup),
}

impl<'de> Deserialize<'de> for Clause {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let parsed = if value.get("clauses").is_some() {
            serde_json::from_value(value).map(Self::Group)
        } else {
            serde_json::from_value(value).map(Self::One)
        };
        parsed.map_err(D::Error::custom)
    }
}

/// Clauses joined by `and` / `or`, nestable.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterGroup {
    #[serde(default)]
    pub op: Junction,
    #[serde(default)]
    pub clauses: Vec<Clause>,
}

impl FilterGroup {
    /// Every clause with its location, depth first.
    pub(crate) fn walk<'a>(&'a self, at: &str, visit: &mut dyn FnMut(String, &'a FilterClause)) {
        for (index, clause) in self.clauses.iter().enumerate() {
            let here = format!("{at}.clauses[{index}]");
            match clause {
                Clause::One(one) => visit(here, one),
                Clause::Group(group) => group.walk(&here, visit),
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRange {
    #[serde(default)]
    named_range: Option<String>,
    #[serde(default)]
    a1: Option<String>,
}

/// A cell range: A1 notation or a named range, exactly one of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawRange")]
pub struct CellRange {
    pub named_range: Option<String>,
    pub a1: Option<String>,
}

impl TryFrom<RawRange> for CellRange {
    type Error = &'static str;

    fn try_from(raw: RawRange) -> std::result::Result<Self, Self::Error> {
        let set = |v: &Option<String>| v.as_deref().is_some_and(|v| !v.is_empty());
        if set(&raw.named_range) == set(&raw.a1) {
            return Err("a range carries either 'named_range' or 'a1', not both");
        }
        Ok(Self { named_range: raw.named_range, a1: raw.a1 })
    }
}

impl CellRange {
    /// The range as the Sheets values API takes it.
    pub fn render(&self) -> &str {
        [&self.named_range, &self.a1].into_iter().flatten().find(|v| !v.is_empty()).map_or("", String::as_str)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadMode {
    /// Every row, filtered and projected.
    #[default]
    Rows,
    /// The first row whose key matches.
    RowByKey,
    /// One range, as it is.
    Cells,
}

impl ReadMode {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rows => "rows",
            Self::RowByKey => "row_by_key",
            Self::Cells => "cells",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnMissingRead {
    #[default]
    Null,
    Error,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ValueRender {
    FormattedValue,
    /// `1234.5`, not `"1,234.50 kr"`: a binding feeds a program.
    #[default]
    UnformattedValue,
    Formula,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DateRender {
    SerialNumber,
    #[default]
    FormattedString,
}

/// What a read binding reads.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReadSpec {
    pub mode: ReadMode,
    /// The projection; required unless a transform does the projecting.
    pub columns: Vec<String>,
    pub filter: Option<FilterGroup>,
    pub limit: Option<u64>,
    pub key_column: Option<String>,
    pub key_value: Option<TaggedValue>,
    pub on_missing: OnMissingRead,
    pub range: Option<CellRange>,
    pub value_render: ValueRender,
    pub date_render: DateRender,
}

/// One range and its value, for `set_cells`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellWrite {
    pub range: CellRange,
    pub value: TaggedValue,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteMode {
    #[default]
    UpdateByKey,
    AppendRow,
    SetCells,
}

impl WriteMode {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UpdateByKey => "update_by_key",
            Self::AppendRow => "append_row",
            Self::SetCells => "set_cells",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnMissingWrite {
    #[default]
    Error,
    Append,
    Skip,
}

/// How Sheets stores a written value.
///
/// `RAW` is the default for safety: with `USER_ENTERED` a value from workflow
/// state that starts with `=` becomes a live formula, evaluated with the
/// permissions of whoever opens the sheet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputOption {
    #[default]
    #[serde(rename = "RAW")]
    Raw,
    #[serde(rename = "USER_ENTERED")]
    UserEntered,
}

/// What an empty value does to its cell.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlankPolicy {
    #[default]
    Skip,
    Clear,
}

/// What a write binding writes. A column absent from `columns` is never
/// touched, which is what makes a write safe next to people editing the sheet.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WriteSpec {
    pub mode: WriteMode,
    pub key_column: Option<String>,
    pub key_value: Option<TaggedValue>,
    pub on_missing: OnMissingWrite,
    pub value_input_option: InputOption,
    /// Lets values become formulas under `USER_ENTERED`.
    pub allow_formulas: bool,
    pub blank_policy: BlankPolicy,
    pub columns: BTreeMap<String, TaggedValue>,
    pub cells: Vec<CellWrite>,
}

/// What a generated read promises to return.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputShape {
    #[default]
    Records,
    Record,
    Value,
}

impl OutputShape {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Records => "records",
            Self::Record => "record",
            Self::Value => "value",
        }
    }
}

/// The generated transform of a tier-2 binding: it computes values, while the
/// document, the tab and the writable columns stay declared by the binding.
/// Stored inline, not in the script library, so nothing can call it outside
/// the checks around it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputeSpec {
    /// `sheets_tx_<8 hex>`, derived from the code.
    #[serde(default)]
    pub script_id: String,
    #[serde(default)]
    pub content_hash: String,
    #[serde(default = "one")]
    pub signature_version: i64,
    /// `def transform(records, params)`.
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub output_shape: OutputShape,
    #[serde(default)]
    pub rationale: String,
    /// Off until a person has looked at the code and its output.
    #[serde(default)]
    pub activated: bool,
    #[serde(default)]
    pub stale: bool,
    #[serde(default)]
    pub stale_reason: String,
    /// Identity of the compile request; an unchanged one calls no model.
    #[serde(default)]
    pub cache_key: String,
}

impl Default for ComputeSpec {
    fn default() -> Self {
        Self {
            script_id: String::new(),
            content_hash: String::new(),
            signature_version: 1,
            code: String::new(),
            output_shape: OutputShape::default(),
            rationale: String::new(),
            activated: false,
            stale: false,
            stale_reason: String::new(),
            cache_key: String::new(),
        }
    }
}

/// Frozen input and output of a transform: its regression test.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GoldenFixture {
    pub input_rows: Vec<Vec<Value>>,
    pub output: Value,
    pub input_hash: String,
    pub output_hash: String,
    pub verified_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Author {
    #[default]
    Human,
    Llm,
}

/// How the binding came to be. Never taken from a caller: provenance that can
/// be posted proves nothing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BindingResolution {
    pub tier: super::BindingTier,
    /// What the transform was asked to do. Untrusted text.
    pub instruction: Option<String>,
    pub answers: BTreeMap<String, String>,
    pub authored_by: Author,
    pub model_id: Option<String>,
    pub compiled_at: Option<DateTime<Utc>>,
    pub script_id: Option<String>,
    /// Stops regeneration: it would overwrite somebody's fix.
    pub edited_by_human: bool,
    pub golden: Option<GoldenFixture>,
}

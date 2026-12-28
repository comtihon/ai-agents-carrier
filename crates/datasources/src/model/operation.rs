use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use carrier_core::{Object, Value};

/// JSON type of an operation parameter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamType {
    #[default]
    String,
    Number,
    Boolean,
    Array,
    Object,
}

impl ParamType {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::Array => "array",
            Self::Object => "object",
        }
    }
}

const fn yes() -> bool {
    true
}

/// One input the caller supplies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParamSpec {
    pub name: String,
    #[serde(default, rename = "type")]
    pub kind: ParamType,
    #[serde(default = "yes")]
    pub required: bool,
    #[serde(default)]
    pub description: String,
    /// Fills a missing value, also of a required parameter; null = no default.
    #[serde(default)]
    pub default: Value,
}

impl ParamSpec {
    /// A required string parameter.
    pub fn string(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: ParamType::String,
            required: true,
            description: String::new(),
            default: Value::Null,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaginateType {
    /// The next cursor is read from the response (`cursor_path`).
    Cursor,
    /// A 1-based page number.
    #[default]
    Page,
    /// The number of items already fetched.
    Offset,
}

/// Where pagination arguments go.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageLocation {
    /// GraphQL: variables; reading verbs: query string; others: JSON body.
    #[default]
    Auto,
    Query,
    Body,
    Variables,
}

/// How the pages of an operation are walked. Declaring it makes paging the
/// source's business: a caller says how many records it wants, never which page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Paginate {
    #[serde(default, rename = "type")]
    pub kind: PaginateType,
    /// JMESPath of the next cursor in the raw response.
    #[serde(default)]
    pub cursor_path: Option<String>,
    /// JMESPath of the items in a raw page. Without it (or a `mapping`) an
    /// object-shaped page never looks empty and the walk runs to `max_pages`.
    #[serde(default)]
    pub items_path: Option<String>,
    /// Argument carrying the cursor, page or offset. In a body or variables it
    /// may be a dotted path (`pagination.skip`).
    pub param: String,
    /// Argument carrying the page size; lets a small limit fetch a small page.
    #[serde(default)]
    pub size_param: Option<String>,
    #[serde(default = "page_size")]
    pub page_size: i64,
    #[serde(default)]
    pub location: PageLocation,
    /// 0 = until the API has no more; `max_result_bytes` still applies.
    #[serde(default = "max_pages")]
    pub max_pages: i64,
    /// JMESPath of the API's own total, used to log the projected size.
    #[serde(default)]
    pub total_path: Option<String>,
}

const fn page_size() -> i64 {
    100
}

const fn max_pages() -> i64 {
    10
}

/// Attempts and the first delay; it doubles with every attempt.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RetryPolicy {
    pub attempts: i64,
    pub backoff: f64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self { attempts: 1, backoff: 0.5 }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CachePolicy {
    /// 0 = no caching.
    pub ttl_seconds: i64,
    /// Overrides the key derived from the inputs; supports `{params.x}`.
    pub key_template: Option<String>,
}

fn get() -> String {
    "GET".into()
}

/// One named call of a data source.
///
/// Templates may use `{params.<name>}` and `{<operation>.<path>}`; the latter
/// makes the operation depend on another one of the same source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationDefinition {
    pub name: String,
    #[serde(default = "get")]
    pub method: String,
    /// Read by agents: it is what tells similar operations of one source apart.
    #[serde(default)]
    pub description: String,
    /// HTTP: appended to `base_url`.
    #[serde(default)]
    pub path: Option<String>,
    /// GraphQL document.
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub variables: Option<Object>,
    /// BigQuery `SELECT`. Parameters are bound as `@name`, never rendered into
    /// the text: that would be SQL injection by construction.
    #[serde(default)]
    pub sql: Option<String>,
    #[serde(default)]
    pub params: Vec<ParamSpec>,
    /// Query-string arguments of every verb; other parameters of a writing
    /// verb go into the JSON body.
    #[serde(default)]
    pub query_params: Option<BTreeMap<String, String>>,
    /// Overrides the source's policy, e.g. a single attempt for an append.
    #[serde(default)]
    pub retries: Option<RetryPolicy>,
    /// Overrides what the verb says about needing approval.
    #[serde(default)]
    pub destructive: Option<bool>,
    #[serde(default)]
    pub response_schema: Option<Object>,
    /// JMESPath applied to the response.
    #[serde(default)]
    pub mapping: Option<String>,
    #[serde(default)]
    pub paginate: Option<Paginate>,
}

impl OperationDefinition {
    /// An operation with only a name and a verb.
    pub fn new(name: impl Into<String>, method: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            method: method.into(),
            description: String::new(),
            path: None,
            query: None,
            variables: None,
            sql: None,
            params: Vec::new(),
            query_params: None,
            retries: None,
            destructive: None,
            response_schema: None,
            mapping: None,
            paginate: None,
        }
    }

    /// Upper-case verb.
    pub fn verb(&self) -> String {
        if self.method.is_empty() {
            get()
        } else {
            self.method.to_uppercase()
        }
    }

    /// Whether loose parameters travel in the query string.
    pub fn reads_by_verb(&self) -> bool {
        matches!(self.verb().as_str(), "GET" | "HEAD" | "OPTIONS" | "DELETE")
    }
}

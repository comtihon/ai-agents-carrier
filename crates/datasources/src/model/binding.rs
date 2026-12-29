use serde::{Deserialize, Serialize};

use super::binding_parts::{
    BindingResolution, ComputeSpec, ReadSpec, SheetDocument, SheetSchema, TaggedValue, WriteSpec,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingKind {
    Read,
    Write,
}

/// Whether a binding is a filled-in form or also carries generated code.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingTier {
    #[default]
    Binding,
    Script,
}

impl BindingTier {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Binding => "binding",
            Self::Script => "script",
        }
    }
}

/// Where a read's result is published.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BindingOutput {
    pub key: String,
}

const fn version() -> i64 {
    1
}

/// A named read from or write to one tab of a spreadsheet, as plain data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SheetBinding {
    #[serde(default = "version")]
    pub version: i64,
    pub name: String,
    pub document: SheetDocument,
    pub schema: SheetSchema,
    pub operation: BindingKind,
    #[serde(default)]
    pub read: Option<ReadSpec>,
    #[serde(default)]
    pub write: Option<WriteSpec>,
    #[serde(default)]
    pub output: BindingOutput,
    /// Tier 2 only.
    #[serde(default)]
    pub compute: Option<ComputeSpec>,
    #[serde(default)]
    pub resolution: BindingResolution,
}

impl SheetBinding {
    fn values(&self) -> Vec<&TaggedValue> {
        let mut found: Vec<&TaggedValue> = Vec::new();
        if let Some(read) = &self.read {
            found.extend(&read.key_value);
            if let Some(filter) = &read.filter {
                filter.walk("", &mut |_, clause| found.push(&clause.value));
            }
        }
        if let Some(write) = &self.write {
            found.extend(&write.key_value);
            found.extend(write.columns.values());
            found.extend(write.cells.iter().map(|c| &c.value));
        }
        found
    }

    /// State paths the caller has to supply, in a stable order: the compiled
    /// operation's parameters are built from them.
    pub fn state_paths(&self) -> Vec<&str> {
        let mut paths = Vec::new();
        for path in self.values().into_iter().filter_map(TaggedValue::path) {
            if !path.starts_with(super::COMPUTE_PATH_PREFIX) && !paths.contains(&path) {
                paths.push(path);
            }
        }
        paths
    }

    /// Columns the transform has to produce, taken from `compute.<column>`.
    pub fn compute_fields(&self) -> Vec<&str> {
        let mut fields = Vec::new();
        for field in self.values().into_iter().filter_map(TaggedValue::compute_field) {
            if !fields.contains(&field) {
                fields.push(field);
            }
        }
        fields
    }

    /// Every column the binding names, with where it names it.
    pub fn referenced_columns(&self) -> Vec<(String, &str)> {
        let mut found: Vec<(String, &str)> = Vec::new();
        if let Some(read) = &self.read {
            found.extend(read.columns.iter().map(|c| ("read.columns".to_owned(), c.as_str())));
            found.extend(
                read.key_column.iter().filter(|c| !c.is_empty()).map(|c| ("read.key_column".to_owned(), c.as_str())),
            );
            if let Some(filter) = &read.filter {
                filter.walk("read.filter", &mut |at, clause| found.push((format!("{at}.column"), &clause.column)));
            }
        }
        if let Some(write) = &self.write {
            found.extend(
                write.key_column.iter().filter(|c| !c.is_empty()).map(|c| ("write.key_column".to_owned(), c.as_str())),
            );
            found.extend(write.columns.keys().map(|c| ("write.columns".to_owned(), c.as_str())));
        }
        found
    }

    /// The compiled operation writes values a model's code computed.
    pub fn is_generated_write(&self) -> bool {
        self.operation == BindingKind::Write && self.compute.is_some()
    }
}

use std::collections::BTreeSet;
use std::sync::LazyLock;

use carrier_core::step::Step;
use carrier_core::{Error, Object, Result, Value};
use regex::Regex;
use serde::Deserialize;

use crate::fields;
use crate::scripts::PythonSpec;

const MAX_DEPTH: usize = 6;

/// An ordered list of parts; one of them is the result.
#[derive(Debug)]
pub struct Level {
    pub parts: Vec<Part>,
    pub output: String,
}

#[derive(Debug)]
pub struct Part {
    pub id: String,
    pub kind: PartKind,
}

#[derive(Debug)]
pub enum PartKind {
    Source(Box<SourcePart>),
    Python(Box<PythonSpec>),
    Nested(Level),
}

impl PartKind {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Source(_) => "data_source",
            Self::Python(_) => "python",
            Self::Nested(_) => "combined_datasource",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultMode {
    #[default]
    Auto,
    Ram,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SourcePart {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub operation: String,
    #[serde(default, deserialize_with = "fields::object")]
    pub params: Object,
    /// Parameter sets, one call each; excludes a loop over a list parameter.
    #[serde(default)]
    pub for_each: Option<Value>,
    #[serde(default, deserialize_with = "fields::count")]
    pub limit: Option<u64>,
    #[serde(default, deserialize_with = "fields::keyword")]
    pub result_mode: ResultMode,
    #[serde(default, deserialize_with = "fields::count")]
    pub concurrency: Option<u64>,
    #[serde(default, deserialize_with = "fields::flag")]
    pub fail_on_error: bool,
    /// Keep `{param, error}` records of failed calls.
    #[serde(default, deserialize_with = "fields::flag")]
    pub include_errors: bool,
}

impl Level {
    /// Parse and check a step; the error lists every problem.
    pub fn of(step: &Step) -> Result<Self> {
        let mut problems = Vec::new();
        let place = format!("combined_datasource step '{}'", step.id);
        let level = Self::parse(&place, &step.config, &BTreeSet::new(), 1, &mut problems);
        match level {
            Some(level) if problems.is_empty() => Ok(level),
            _ => Err(Error::Invalid(problems.join("; "))),
        }
    }

    /// Every part, depth first, with its dotted path.
    pub fn flatten(&self, prefix: &str) -> Vec<(String, &Part)> {
        let mut all = Vec::new();
        for part in &self.parts {
            let path = format!("{prefix}{}", part.id);
            all.push((path.clone(), part));
            if let PartKind::Nested(level) = &part.kind {
                all.extend(level.flatten(&format!("{path}.")));
            }
        }
        all
    }

    fn parse(
        place: &str,
        config: &Object,
        outer: &BTreeSet<String>,
        depth: usize,
        problems: &mut Vec<String>,
    ) -> Option<Self> {
        if depth > MAX_DEPTH {
            problems.push(format!("{place}: nested deeper than {MAX_DEPTH} levels"));
            return None;
        }
        let Some(entries) = config.get("parts").and_then(Value::as_array).filter(|parts| !parts.is_empty()) else {
            problems.push(format!("{place}: `parts` must be a non-empty list"));
            return None;
        };
        let id_of = |entry: &Value| entry["id"].as_str().filter(|id| !id.is_empty()).map(str::to_owned);
        let mut visible = outer.clone();
        let mut parts: Vec<Part> = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let (Some(id), Some(fields)) = (id_of(entry), entry.as_object()) else {
                problems.push(format!("{place} part {index}: missing `id`"));
                continue;
            };
            let mut scope = Scope {
                place: format!("{place} part '{id}'"),
                later: entries[index + 1..].iter().filter_map(id_of).collect(),
                visible: &visible,
                id: &id,
                problems,
            };
            if visible.contains(&id) {
                scope.report(format!("duplicate part id '{id}'"));
            }
            if let Some(kind) = scope.part(fields, depth) {
                parts.push(Part { id: id.clone(), kind });
            }
            visible.insert(id);
        }
        let output = config.get("output").and_then(Value::as_str).filter(|o| !o.is_empty());
        if let Some(output) = output.filter(|output| !entries.iter().any(|e| id_of(e).as_deref() == Some(*output))) {
            problems.push(format!("{place}: `output: {output}` names no part of it"));
        }
        let output = output.map(str::to_owned).or_else(|| entries.last().and_then(id_of))?;
        Some(Self { parts, output })
    }
}

/// What the checks of one part look at.
struct Scope<'a> {
    place: String,
    id: &'a str,
    visible: &'a BTreeSet<String>,
    later: BTreeSet<String>,
    problems: &'a mut Vec<String>,
}

impl Scope<'_> {
    fn report(&mut self, problem: String) {
        self.problems.push(format!("{}: {problem}", self.place));
    }

    fn part(&mut self, fields: &Object, depth: usize) -> Option<PartKind> {
        match fields.get("type").and_then(Value::as_str) {
            Some("data_source") => {
                let part: SourcePart = self.read(fields)?;
                for (field, value) in [("source", &part.source), ("operation", &part.operation)] {
                    if value.is_empty() {
                        self.report(format!("missing `{field}`"));
                    }
                }
                self.templates(&Value::Object(part.params.clone()), "params template");
                match &part.for_each {
                    None => {}
                    Some(each @ (Value::String(_) | Value::Array(_))) => self.templates(each, "for_each template"),
                    Some(_) => self.report("`for_each` must be a template or a list of mappings".into()),
                }
                Some(PartKind::Source(Box::new(part)))
            }
            Some("python") => {
                let part: PythonSpec = self.read(fields)?;
                self.script(&part);
                Some(PartKind::Python(Box::new(part)))
            }
            Some("combined_datasource") => {
                Level::parse(&self.place, fields, self.visible, depth + 1, self.problems).map(PartKind::Nested)
            }
            other => {
                self.report(format!(
                    "unknown part type '{}' (expected one of data_source, python, combined_datasource)",
                    other.unwrap_or_default()
                ));
                None
            }
        }
    }

    fn read<T: serde::de::DeserializeOwned>(&mut self, fields: &Object) -> Option<T> {
        serde_json::from_value(Value::Object(fields.clone())).map_err(|e| self.report(e.to_string())).ok()
    }

    fn script(&mut self, part: &PythonSpec) {
        if part.script_id.is_none() && part.code.is_none() {
            self.report("needs `script_id` or `code`".into());
        }
        if part.has_workspace() {
            self.report("a part has no `workspace`; use a python step".into());
        }
        if let Err(error) = part.validate() {
            self.report(error.to_string());
        }
        if let Some(stream) = part.stream.as_ref().filter(|stream| !self.visible.contains(*stream)) {
            let kind = if self.later.contains(stream) { "a later part" } else { "no earlier part" };
            self.report(format!("`stream: {stream}` names {kind}"));
        }
        for name in parts_read_by(part.code.as_deref().unwrap_or_default()) {
            if !self.visible.contains(&name) && !self.refers(&name, "code") {
                self.report(format!("code reads parts['{name}'], which is no earlier part"));
            }
        }
    }

    fn templates(&mut self, value: &Value, what: &str) {
        let mut names = BTreeSet::new();
        template_heads(value, &mut names);
        for name in names {
            self.refers(&name, what);
        }
    }

    /// Report a reference to this part or to a later one; whether it was one.
    /// Any other unknown name is a key of the workflow's state.
    fn refers(&mut self, name: &str, what: &str) -> bool {
        if name == self.id {
            self.report(format!("{what} references itself"));
        } else if self.later.contains(name) && !self.visible.contains(name) {
            self.report(format!(
                "{what} references part '{name}', which runs later (forward reference) -- parts run in the order listed"
            ));
        } else {
            return false;
        }
        true
    }
}

/// Names used as `{name...}` anywhere in `value`.
fn template_heads(value: &Value, names: &mut BTreeSet<String>) {
    static HEAD: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\{([A-Za-z_][A-Za-z0-9_]*)").ok());
    match value {
        Value::String(text) => {
            let found = HEAD.iter().flat_map(|head| head.captures_iter(text));
            names.extend(found.map(|captures| captures[1].to_owned()));
        }
        Value::Array(items) => items.iter().for_each(|item| template_heads(item, names)),
        Value::Object(map) => map.values().for_each(|item| template_heads(item, names)),
        _ => {}
    }
}

/// Part ids a script reads as `parts["id"]` or `parts.get("id")`.
pub fn parts_read_by(code: &str) -> BTreeSet<String> {
    static ACCESS: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r#"parts\s*(?:\[\s*['"]([A-Za-z_][\w\-]*)['"]\s*\]|\.get\(\s*['"]([A-Za-z_][\w\-]*)['"])"#).ok()
    });
    let found = ACCESS.iter().flat_map(|access| access.captures_iter(code));
    found.filter_map(|captures| captures.get(1).or(captures.get(2)).map(|name| name.as_str().to_owned())).collect()
}

use std::fmt;
use std::time::Instant;

use carrier_core::model::{DataRef, DataShape};
use carrier_core::ports::{DataSourceCall, StreamOrigin};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_datasources::records;
use chrono::{SecondsFormat, Utc};
use futures::future::BoxFuture;
use futures::{stream, FutureExt, StreamExt};

use super::looping::{self, Elements, Loop};
use super::spec::{parts_read_by, Level, Part, PartKind, ResultMode, SourcePart};
use super::Tools;
use crate::scripts::{PythonCall, PythonSpec};
use crate::template;

/// Larger outputs of parts that are not the step's result are stored, so a
/// person can look at them; the trace names them.
const KEEP_FROM_BYTES: usize = 16 * 1024;

/// A part failed; the parts after it did not run.
#[derive(Debug)]
pub struct PartFailure {
    /// Dotted path of the part.
    pub path: String,
    pub error: Error,
}

impl fmt::Display for PartFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "part '{}': {}", self.path, self.error)
    }
}

/// What a part reports besides its output.
#[derive(Debug, Default)]
pub struct Tally {
    pub calls: u64,
    pub error_count: u64,
    /// The first few.
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub loop_param: Option<String>,
    /// Trace of a nested pipeline and its output part.
    pub nested: Option<(Vec<Value>, String)>,
}

/// One execution of the step.
#[derive(Clone, Copy)]
pub struct Pipeline<'a> {
    pub tools: &'a Tools,
    pub step_id: &'a str,
    pub run_id: &'a str,
    pub workflow_id: &'a str,
    pub state: &'a Object,
}

impl<'a> Pipeline<'a> {
    /// The chosen part's output, and the trace of every part.
    pub async fn run(self, level: &'a Level) -> (Result<Value, PartFailure>, Vec<Value>) {
        self.level(level, Object::new(), String::new()).await
    }

    fn level(
        self,
        level: &'a Level,
        mut outputs: Object,
        prefix: String,
    ) -> BoxFuture<'a, (Result<Value, PartFailure>, Vec<Value>)> {
        async move {
            let mut trace = Vec::with_capacity(level.parts.len());
            let mut parts = level.parts.iter();
            while let Some(part) = parts.next() {
                let path = format!("{prefix}{}", part.id);
                let (started_at, started) = (Utc::now(), Instant::now());
                let mut tally = Tally::default();
                let result = self.part(part, &path, &outputs, &mut tally).await;
                let mut entry = json!({
                    "id": part.id, "path": path, "type": part.kind.name(),
                    "status": if result.is_ok() { "finished" } else { "failed" },
                    "started_at": started_at.to_rfc3339_opts(SecondsFormat::Millis, true),
                    "duration_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "records": result.as_ref().ok().and_then(record_count),
                });
                if let (Err(failure), true) = (&result, tally.errors.is_empty()) {
                    tally.errors.push(failure.to_string());
                    tally.error_count = 1;
                }
                tally.write_to(&mut entry);
                match result {
                    Ok(value) => {
                        entry["output"] = self.keep(&path, &value).await;
                        trace.push(entry);
                        outputs.insert(part.id.clone(), value);
                    }
                    Err(failure) => {
                        trace.push(entry);
                        trace.extend(parts.map(|rest| {
                            json!({
                                "id": rest.id, "path": format!("{prefix}{}", rest.id), "type": rest.kind.name(),
                                "status": "skipped",
                            })
                        }));
                        return (Err(failure), trace);
                    }
                }
            }
            (Ok(outputs.remove(&level.output).unwrap_or_default()), trace)
        }
        .boxed()
    }

    async fn part(self, part: &'a Part, path: &str, outputs: &Object, tally: &mut Tally) -> Result<Value, PartFailure> {
        let result = match &part.kind {
            PartKind::Source(call) => self.source(call, path, outputs, tally).await,
            PartKind::Python(spec) => self.script(spec, path, outputs, tally).await,
            PartKind::Nested(level) => {
                let (result, trace) = self.level(level, outputs.clone(), format!("{path}.")).await;
                tally.nested = Some((trace, level.output.clone()));
                return result;
            }
        };
        result.map_err(|error| PartFailure { path: path.to_owned(), error })
    }

    async fn source(self, part: &SourcePart, path: &str, outputs: &Object, tally: &mut Tally) -> Result<Value> {
        let info = self.tools.sources.describe(&part.source, &part.operation, self.workflow_id).await?;
        if info.destructive {
            return Err(Error::Invalid(format!(
                "operation '{}' is destructive; use a data_source step",
                part.operation
            )));
        }
        let mut scope = self.state.clone();
        scope.extend(outputs.clone());
        let mut call = DataSourceCall {
            source: part.source.clone(),
            operation: part.operation.clone(),
            params: template::deep_object(&part.params, &scope),
            limit: part.limit,
            inline: false,
            run_id: self.run_id.to_owned(),
            step_id: format!("{}.{path}", self.step_id),
            workflow_id: self.workflow_id.to_owned(),
        };
        let elements = looping::elements(part, &call.params, &scope, &info.array_params)?;
        let Some(Elements { param, items }) = elements else {
            tally.calls = 1;
            call.inline = part.result_mode == ResultMode::Ram;
            return self.tools.sources.call(call).await;
        };
        tally.loop_param = Some(param.clone().unwrap_or_else(|| "for_each".into()));
        let reference =
            Loop { part, call, param, max_bytes: info.max_result_bytes }.run(self.tools, items, tally).await?;
        if part.result_mode == ResultMode::Ram {
            return records::load(&*self.tools.streams, &reference, self.tools.limits.read_all()).await;
        }
        Ok(reference.to_state())
    }

    async fn script(self, spec: &PythonSpec, path: &str, outputs: &Object, tally: &mut Tally) -> Result<Value> {
        let python = &self.tools.python;
        let code = python.library.code(spec.script_id.as_deref(), spec.code.as_deref()).await?;
        let stream = match &spec.stream {
            None => None,
            Some(name) => Some(outputs.get(name).and_then(DataRef::of).ok_or_else(|| {
                Error::Invalid(format!("`stream: {name}` does not name an earlier data source part output"))
            })?),
        };
        let parts = self.readable(outputs, &parts_read_by(&code), spec.stream.as_deref()).await?;
        let mut state = self.state.clone();
        state.insert("parts".into(), parts.clone().into());
        tally.calls = 1;
        let call = PythonCall {
            code,
            state,
            globals: Object::from_iter([("parts".to_owned(), parts.into())]),
            stream: stream.as_ref(),
            run_id: self.run_id,
            step_id: format!("{}.{path}", self.step_id),
        };
        let (output, _) = python.run(spec, call).await?;
        match output.as_object() {
            Some(fields) if fields.len() == 1 && fields.contains_key("error") => {
                Err(Error::Invalid(format!("script returned error: {}", carrier_expr::python_str(&fields["error"]))))
            }
            _ => Ok(output),
        }
    }

    /// Outputs for a script's `parts`: data source results it names are
    /// loaded, within one memory limit for all of them.
    async fn readable(
        self,
        outputs: &Object,
        named: &std::collections::BTreeSet<String>,
        stream: Option<&str>,
    ) -> Result<Object> {
        let limit = self.tools.limits.read_all();
        let mut budget = limit;
        let mut parts = outputs.clone();
        for (id, value) in &mut parts {
            let Some(reference) = DataRef::of(value) else { continue };
            if !named.contains(id) || stream == Some(id) {
                continue;
            }
            if budget.is_some_and(|left| reference.bytes > left) {
                return Err(Error::Invalid(format!(
                    "parts['{id}'] is {} bytes; loading it would pass STREAM_READ_ALL_MAX_BYTES -- read it with \
                     `stream: {id}` instead",
                    reference.bytes
                )));
            }
            budget = budget.map(|left| left - reference.bytes);
            *value = records::load(&*self.tools.streams, &reference, limit).await?;
        }
        Ok(parts)
    }

    /// What the trace says about a part's output: a short reference, or
    /// nothing for a small one.
    async fn keep(self, path: &str, value: &Value) -> Value {
        let reference = match DataRef::of(value) {
            Some(reference) => reference,
            None if value.to_string().len() < KEEP_FROM_BYTES => return Value::Null,
            None => {
                let (shape, items) = match value {
                    Value::Array(items) => (DataShape::List, items.clone()),
                    document => (DataShape::Value, vec![document.clone()]),
                };
                let operation = format!("{}.{path}", self.step_id);
                let origin = StreamOrigin { operation, shape, ..StreamOrigin::default() };
                match self.tools.streams.write(origin, stream::iter(items.into_iter().map(Ok)).boxed()).await {
                    Ok(reference) => reference,
                    Err(error) => {
                        tracing::warn!(run = self.run_id, step = self.step_id, path, %error, "cannot keep a part's output");
                        return Value::Null;
                    }
                }
            }
        };
        json!({
            "__stream__": 1, "id": reference.id, "items": reference.items, "bytes": reference.bytes,
            "truncated": reference.truncated,
        })
    }
}

impl Tally {
    fn write_to(self, entry: &mut Value) {
        entry["calls"] = self.calls.into();
        entry["error_count"] = self.error_count.into();
        entry["errors"] = self.errors.into();
        if !self.warnings.is_empty() {
            entry["warnings"] = self.warnings.into();
        }
        if let Some(param) = self.loop_param {
            entry["loop_param"] = param.into();
        }
        if let Some((parts, output)) = self.nested {
            entry["parts"] = parts.into();
            entry["output_part"] = output.into();
        }
    }
}

fn record_count(value: &Value) -> Option<u64> {
    if let Some(reference) = DataRef::of(value) {
        return Some(reference.items);
    }
    let list = match value {
        Value::Array(items) => Some(items),
        Value::Object(map) => {
            ["project_ids", "ids", "items", "rows", "records"].iter().find_map(|key| map.get(*key)?.as_array())
        }
        _ => None,
    };
    list.map(|items| items.len() as u64)
}

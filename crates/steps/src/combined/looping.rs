//! One data source call per element of a list.

use std::sync::{Arc, Mutex, PoisonError};

use carrier_core::model::{DataRef, DataShape};
use carrier_core::ports::{DataSourceCall, RecordStream, StreamOrigin};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_datasources::records;
use futures::{stream, StreamExt};

use super::run::Tally;
use super::spec::SourcePart;
use super::Tools;
use crate::template;

const CONCURRENCY: u64 = 5;
/// Largest response of one call that is put into the common result.
const ELEMENT_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// Errors the trace quotes; all are counted.
const TRACE_ERRORS: usize = 10;

pub enum Items {
    List(Vec<Value>),
    Stream(DataRef),
}

/// What a part loops over.
pub struct Elements {
    /// The looping parameter; `None` = `for_each`, whose elements are whole
    /// parameter sets.
    pub param: Option<String>,
    pub items: Items,
}

/// Decide whether a part loops: over `for_each`, or over the one parameter
/// that got a list although the operation does not take one.
pub fn elements(
    part: &SourcePart,
    params: &Object,
    scope: &Object,
    array_params: &[String],
) -> Result<Option<Elements>> {
    let loops = |name: &str| !array_params.iter().any(|param| param == name);
    let lists: Vec<&str> =
        params.iter().filter(|(name, value)| value.is_array() && loops(name)).map(|(name, _)| name.as_str()).collect();
    if let Some(each) = &part.for_each {
        let items = match whole_stream(each, scope) {
            Some(reference) => Items::Stream(reference),
            None => match template::deep(each, scope) {
                Value::Array(items) => Items::List(items),
                other => {
                    let got = carrier_expr::python_str(&other).chars().take(80).collect::<String>();
                    return Err(Error::Invalid(format!("`for_each` resolved to '{got}', expected a list of mappings")));
                }
            },
        };
        return match lists.first() {
            Some(name) => Err(Error::Invalid(format!("`for_each` and list param '{name}' both drive a loop; use one"))),
            None => Ok(Some(Elements { param: None, items })),
        };
    }
    let streams = part.params.iter().filter(|(name, _)| loops(name)).filter_map(|(name, template)| {
        let reference = whole_stream(template, scope).filter(|r| r.shape == DataShape::List)?;
        Some((name.as_str(), Items::Stream(reference)))
    });
    let lists = lists.iter().map(|name| (*name, Items::List(params[*name].as_array().cloned().unwrap_or_default())));
    let mut candidates = lists.chain(streams);
    let Some((name, items)) = candidates.next() else { return Ok(None) };
    if let Some((other, _)) = candidates.next() {
        return Err(Error::Invalid(format!(
            "params '{name}' and '{other}' are both lists; only one param may drive a loop"
        )));
    }
    Ok(Some(Elements { param: Some(name.to_owned()), items }))
}

/// The data source result a template that is exactly `{name}` stands for.
fn whole_stream(template: &Value, scope: &Object) -> Option<DataRef> {
    let name = template.as_str()?.strip_prefix('{')?.strip_suffix('}')?;
    DataRef::of(scope.get(name)?)
}

pub struct Loop<'a> {
    pub part: &'a SourcePart,
    /// The call, without the looping parameter's element.
    pub call: DataSourceCall,
    pub param: Option<String>,
    pub max_bytes: Option<u64>,
}

#[derive(Default)]
struct Counts {
    calls: u64,
    error_count: u64,
    errors: Vec<String>,
}

impl Loop<'_> {
    /// Call once per element, a few at a time, and store the answers in the
    /// order of the elements as `{<param>: element, "result": answer}`.
    pub async fn run(self, tools: &Tools, items: Items, tally: &mut Tally) -> Result<DataRef> {
        let items: RecordStream = match items {
            Items::List(items) => stream::iter(items.into_iter().map(Ok)).boxed(),
            Items::Stream(reference) => records::read(&*tools.streams, &reference).await?,
        };
        let origin = StreamOrigin {
            source_id: self.call.source.clone(),
            operation: self.call.operation.clone(),
            shape: DataShape::List,
            max_bytes: self.max_bytes,
        };
        let counts = Arc::new(Mutex::new(Counts::default()));
        let concurrency = self.part.concurrency.unwrap_or(CONCURRENCY) as usize;
        let one = Arc::new(One {
            tools: tools.clone(),
            call: self.call,
            param: self.param,
            fail_on_error: self.part.fail_on_error,
            include_errors: self.part.include_errors,
            counts: Arc::clone(&counts),
        });
        let answers = items
            .map(move |element| {
                let one = Arc::clone(&one);
                async move { one.answer(element?).await }
            })
            .buffered(concurrency)
            .filter_map(|answer| async move { answer.transpose() })
            .boxed();
        let written = tools.streams.write(origin, answers).await;
        let counts = std::mem::take(&mut *counts.lock().unwrap_or_else(PoisonError::into_inner));
        (tally.calls, tally.error_count, tally.errors) = (counts.calls, counts.error_count, counts.errors);
        let reference = written?;
        if reference.truncated {
            tally.warnings.push("stopped at max_result_bytes".into());
        }
        Ok(reference)
    }
}

struct One {
    tools: Tools,
    call: DataSourceCall,
    param: Option<String>,
    fail_on_error: bool,
    include_errors: bool,
    counts: Arc<Mutex<Counts>>,
}

impl One {
    /// The record of one element; `None` for a failed call nobody asked about.
    async fn answer(&self, element: Value) -> Result<Option<Value>> {
        let key = self.param.as_deref().unwrap_or("params");
        self.count(|counts| counts.calls += 1);
        let error = match self.call(&element).await {
            Ok(result) => return Ok(Some(record(key, element, "result", result))),
            Err(error) => error,
        };
        let message = format!("{key}={element}: {error}");
        self.count(|counts| {
            counts.error_count += 1;
            if counts.errors.len() < TRACE_ERRORS {
                counts.errors.push(message.clone());
            }
        });
        if self.fail_on_error {
            return Err(if error.is_transient() { Error::Unavailable(message) } else { Error::Invalid(message) });
        }
        Ok(self.include_errors.then(|| record(key, element, "error", error.to_string().into())))
    }

    async fn call(&self, element: &Value) -> Result<Value> {
        let mut call = self.call.clone();
        match (&self.param, element) {
            (Some(param), element) => drop(call.params.insert(param.clone(), element.clone())),
            (None, Value::Object(params)) => call.params.extend(params.clone()),
            (None, _) => return Err(Error::Invalid("the for_each element is not a mapping".into())),
        }
        let result = self.tools.sources.call(call).await?;
        match DataRef::of(&result) {
            Some(reference) => records::load(&*self.tools.streams, &reference, Some(ELEMENT_MAX_BYTES)).await,
            None => Ok(result),
        }
    }

    fn count(&self, change: impl FnOnce(&mut Counts)) {
        change(&mut self.counts.lock().unwrap_or_else(PoisonError::into_inner));
    }
}

fn record(key: &str, element: Value, field: &str, value: Value) -> Value {
    json!({ key: element, field: value })
}

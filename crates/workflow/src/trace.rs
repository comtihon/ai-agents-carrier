//! What a run did, for its trace panel: LLM calls, tool calls, steps, tokens.
//!
//! [`TracedLlms`] and [`TracedTools`] wrap the real clients once, at
//! composition. A call made while a step runs is noted for that step's run
//! and stored with the next commit; a call made outside a run is not noted.
//! Lists only grow, up to [`MAX_ENTRIES`], and texts are masked and cut.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use carrier_core::ports::{ChatRequest, ChatResponse, Llm, LlmProvider, McpTools, ToolSpec};
use carrier_core::{json, Object, Result, Value};
use carrier_graph::{Event, StepResult};
use carrier_net::mask::masker;
use chrono::{DateTime, Utc};

/// Entries kept in each list of a run. What comes later is only counted, in
/// `dropped`.
pub const MAX_ENTRIES: usize = 200;
const SUMMARY_CHARS: usize = 300;
/// Read of a text before masking. Longer than a summary, so that a secret at
/// the cut is recognised whole.
const MASKED_CHARS: usize = 4000;

const LLM_CALLS: &str = "llm_calls";
const TOOL_CALLS: &str = "tool_calls";
const TRANSITIONS: &str = "state_transitions";
const ERRORS: &str = "errors";
const TOKENS: [&str; 3] = ["input_tokens", "output_tokens", "total_tokens"];

tokio::task_local! {
    /// The run whose step the current task works for.
    static CURRENT: (Tracer, String);
}

fn summary(text: &str) -> String {
    let start: String = text.trim().chars().take(MASKED_CHARS).collect();
    let masked = masker().mask_text(&start);
    match masked.char_indices().nth(SUMMARY_CHARS) {
        Some((end, _)) => format!("{}…", &masked[..end]),
        None => masked,
    }
}

struct Entry {
    list: &'static str,
    value: Value,
}

/// Notes of the runs executing in this process that are not stored yet.
#[derive(Clone, Default)]
pub(crate) struct Tracer(Arc<Mutex<HashMap<String, Vec<Entry>>>>);

impl Tracer {
    fn notes(&self) -> MutexGuard<'_, HashMap<String, Vec<Entry>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Execute `step` so that the calls it makes are noted for `run_id`.
    pub(crate) async fn scope<F: Future>(&self, run_id: &str, step: F) -> F::Output {
        CURRENT.scope((self.clone(), run_id.to_owned()), step).await
    }

    fn note(list: &'static str, value: Value) {
        // Outside a run there is nobody to show it to.
        let _ = CURRENT.try_with(|(tracer, run_id)| {
            tracer.notes().entry(run_id.clone()).or_default().push(Entry { list, value });
        });
    }

    /// Move the notes of a run into its trace, with what `events` say.
    pub(crate) fn store(&self, run_id: &str, trace: &mut Object, events: &[Event]) {
        begin(trace);
        for event in events {
            match event {
                Event::Started { node, attempt: 1, woken: false, .. } => {
                    append(trace, TRANSITIONS, json!({ "node": node, "timestamp": Utc::now() }));
                }
                Event::Finished { result: StepResult::Failed(error), .. } => {
                    append(trace, ERRORS, summary(error).into());
                }
                _ => {}
            }
        }
        for Entry { list, value } in self.notes().remove(run_id).unwrap_or_default() {
            if list == LLM_CALLS {
                count_tokens(trace, &value);
            }
            append(trace, list, value);
        }
    }

    /// Forget what a run that no longer executes here left.
    pub(crate) fn forget(&self, run_id: &str) {
        self.notes().remove(run_id);
    }
}

/// Clients read every field once there is a trace at all.
fn begin(trace: &mut Object) {
    for list in [LLM_CALLS, TOOL_CALLS, TRANSITIONS] {
        trace.entry(list).or_insert_with(|| json!([]));
    }
    trace.entry("token_usage").or_insert_with(|| json!({ "input_tokens": 0, "output_tokens": 0, "total_tokens": 0 }));
    trace.entry("latency_ms").or_insert_with(|| json!(0.0));
    trace.entry(ERRORS).or_insert_with(|| json!([]));
}

fn append(trace: &mut Object, list: &str, value: Value) {
    match trace.get_mut(list).and_then(Value::as_array_mut) {
        Some(entries) if entries.len() < MAX_ENTRIES => entries.push(value),
        _ => {
            let dropped = trace.get("dropped").and_then(Value::as_u64).unwrap_or_default();
            trace.insert("dropped".into(), (dropped + 1).into());
        }
    }
}

fn count_tokens(trace: &mut Object, call: &Value) {
    let Some(total) = trace.get_mut("token_usage").and_then(Value::as_object_mut) else { return };
    for name in TOKENS {
        let sum = |fields: Option<&Value>| fields.and_then(Value::as_u64).unwrap_or_default();
        let counted = sum(total.get(name)) + sum(call.get(name));
        total.insert(name.into(), counted.into());
    }
}

/// Add the time the run was executing. Waiting for people is not latency.
pub(crate) fn add_latency(trace: &mut Object, since: DateTime<Utc>, now: DateTime<Utc>) {
    let before = trace.get("latency_ms").and_then(Value::as_f64).unwrap_or_default();
    let elapsed = (now - since).as_seconds_f64().max(0.0) * 1000.0;
    trace.insert("latency_ms".into(), json!(before + elapsed));
}

/// Every LLM of a provider, with its calls noted.
pub struct TracedLlms(Arc<dyn LlmProvider>);

impl TracedLlms {
    pub fn new(inner: Arc<dyn LlmProvider>) -> Self {
        Self(inner)
    }
}

impl LlmProvider for TracedLlms {
    fn get(&self, provider: Option<&str>) -> Result<Arc<dyn Llm>> {
        Ok(Arc::new(TracedLlm(self.0.get(provider)?)))
    }

    fn names(&self) -> Vec<String> {
        self.0.names()
    }
}

struct TracedLlm(Arc<dyn Llm>);

#[async_trait]
impl Llm for TracedLlm {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        if CURRENT.try_with(|_| ()).is_err() {
            return self.0.chat(request).await;
        }
        let prompt = request.messages.iter().map(|m| m.content.as_str()).collect::<Vec<_>>().join(" | ");
        let mut call = json!({
            "model": request.model.clone().unwrap_or_else(|| "default".into()),
            "prompt_summary": summary(&prompt),
            "timestamp": Utc::now(),
        });
        let answer = self.0.chat(request).await;
        match &answer {
            Ok(answer) => {
                let usage = &answer.usage;
                call["model"] = answer.model.as_str().into();
                call["response_summary"] = summary(&answer.message.content).into();
                call["input_tokens"] = usage.input_tokens.into();
                call["output_tokens"] = usage.output_tokens.into();
                call["total_tokens"] = (usage.input_tokens + usage.output_tokens).into();
            }
            Err(error) => Tracer::note(ERRORS, format!("LLM error: {}", summary(&error.to_string())).into()),
        }
        Tracer::note(LLM_CALLS, call);
        answer
    }
}

/// MCP tools, with their calls noted.
pub struct TracedTools(Arc<dyn McpTools>);

impl TracedTools {
    pub fn new(inner: Arc<dyn McpTools>) -> Self {
        Self(inner)
    }
}

#[async_trait]
impl McpTools for TracedTools {
    async fn list(&self) -> Result<Vec<ToolSpec>> {
        self.0.list().await
    }

    async fn call(&self, tool: &str, arguments: Object) -> Result<Value> {
        let mut call = json!({
            "tool_name": tool,
            "input_summary": summary(&Value::Object(arguments.clone()).to_string()),
            "timestamp": Utc::now(),
        });
        let answer = self.0.call(tool, arguments).await;
        match &answer {
            Ok(answer) => call["output_summary"] = summary(&answer.to_string()).into(),
            Err(error) => Tracer::note(ERRORS, format!("Tool error: {}", summary(&error.to_string())).into()),
        }
        Tracer::note(TOOL_CALLS, call);
        answer
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::ports::{ChatMessage, ChatRole, Usage};
    use carrier_core::Error;

    use super::*;

    struct Scripted;

    #[async_trait]
    impl Llm for Scripted {
        async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
            if request.messages[0].content == "fail" {
                return Err(Error::Upstream("no answer".into()));
            }
            let usage = Usage { input_tokens: 7, output_tokens: 3, ..Usage::default() };
            Ok(ChatResponse {
                message: ChatMessage::new(ChatRole::Assistant, "x".repeat(400)),
                usage,
                model: "m1".into(),
            })
        }
    }

    impl LlmProvider for Scripted {
        fn get(&self, _: Option<&str>) -> Result<Arc<dyn Llm>> {
            Ok(Arc::new(Self))
        }
        fn names(&self) -> Vec<String> {
            Vec::new()
        }
    }

    async fn ask(text: &str) {
        let llm = TracedLlms::new(Arc::new(Scripted)).get(None).unwrap();
        let messages = ["", text].map(|t| ChatMessage::new(ChatRole::User, if t.is_empty() { text } else { "more" }));
        let _ = llm.chat(ChatRequest { messages: messages.into(), ..ChatRequest::default() }).await;
    }

    #[tokio::test]
    async fn calls_of_a_step_are_stored_with_its_run() {
        let tracer = Tracer::default();
        ask("outside a run").await;
        tracer.scope("r1", ask("hello")).await;
        tracer.scope("r1", ask("fail")).await;
        tracer.scope("r2", ask("other")).await;
        let mut trace = Object::new();
        let started = Event::Started { node: "a".into(), visit: 1, attempt: 1, woken: false };
        tracer.store("r1", &mut trace, &[started]);
        assert_eq!(trace["state_transitions"][0]["node"], "a");
        let call = &trace["llm_calls"][0];
        assert_eq!((&call["model"], &call["prompt_summary"]), (&json!("m1"), &json!("hello | more")));
        assert_eq!(call["response_summary"].as_str().unwrap(), format!("{}…", "x".repeat(300)));
        assert_eq!(trace["llm_calls"].as_array().unwrap().len(), 2);
        assert_eq!(trace["token_usage"], json!({ "input_tokens": 7, "output_tokens": 3, "total_tokens": 10 }));
        assert_eq!(trace["errors"], json!(["LLM error: no answer"]));
        assert_eq!(trace["tool_calls"], json!([]));

        // Stored once.
        tracer.store("r1", &mut trace, &[]);
        assert_eq!(trace["llm_calls"].as_array().unwrap().len(), 2);
        tracer.forget("r2");
        assert!(tracer.notes().is_empty());
    }

    #[test]
    fn a_trace_is_bounded() {
        let mut trace = Object::new();
        let started = |i: usize| Event::Started { node: format!("n{i}"), visit: 1, attempt: 1, woken: false };
        let events: Vec<_> = (0..MAX_ENTRIES + 5).map(started).collect();
        Tracer::default().store("r", &mut trace, &events);
        assert_eq!(trace["state_transitions"].as_array().unwrap().len(), MAX_ENTRIES);
        assert_eq!(trace["dropped"], 5);
    }
}

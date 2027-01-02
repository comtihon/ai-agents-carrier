use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::{DataRef, DataShape, WorkflowDefinition};
use carrier_core::ports::{ChatMessage, ChatRequest, ChatRole, DataStreams, LlmProvider};
use carrier_core::step::{BuildContext, MovedOutput, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_datasources::records;
use carrier_graph::{Node, NodeContext};
use futures::TryStreamExt;
use serde::Deserialize;

use crate::outcome::{Outcome, Output};
use crate::{fields, template, StreamLimits};

/// Characters of sample records added to a prompt.
const SAMPLE_CHARS: usize = 6000;

const CHUNK_TEMPLATE: &str = "{request}\n\nBelow is part {chunk_index} of a larger set of {total_items} records. \
Answer for these records only, and keep the answer short enough to be combined with the others.\nRECORDS:\n{chunk}";

const REDUCE_TEMPLATE: &str = "{request}\n\nBelow are the answers for each part of a set of {total_items} records, \
in order. Combine them into one answer. Do not invent detail that is not in the parts.\n\nPARTS:\n{parts}";

/// `llm`: one prompt, one answer, no tools.
pub struct Llm {
    llms: Arc<dyn LlmProvider>,
    streams: Arc<dyn DataStreams>,
    limits: StreamLimits,
}

impl Llm {
    pub fn new(llms: Arc<dyn LlmProvider>, streams: Arc<dyn DataStreams>, limits: StreamLimits) -> Self {
        Self { llms, streams, limits }
    }
}

/// How an `llm` step reads a data source result.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StreamMode {
    /// The record count and the first few records, labelled as a sample.
    #[default]
    Sample,
    /// The prompt once per chunk, then once over the answers.
    MapReduce,
}

#[derive(Debug, Clone, Deserialize)]
struct Config {
    #[serde(default, deserialize_with = "fields::text")]
    system_prompt: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    user_template: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    llm_provider: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    model: Option<String>,
    #[serde(default, alias = "over", deserialize_with = "fields::text")]
    stream: Option<String>,
    #[serde(default, alias = "spill_mode", deserialize_with = "fields::keyword")]
    stream_mode: StreamMode,
    #[serde(default, deserialize_with = "fields::count")]
    sample_records: Option<u64>,
    #[serde(default, deserialize_with = "fields::count")]
    chunk_items: Option<u64>,
    #[serde(default, deserialize_with = "fields::count")]
    chunk_bytes: Option<u64>,
    #[serde(default, deserialize_with = "fields::count")]
    max_chunks: Option<u64>,
    #[serde(default, deserialize_with = "fields::text")]
    chunk_template: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    reduce_template: Option<String>,
    #[serde(default, deserialize_with = "fields::flag")]
    ignore_errors: bool,
}

#[async_trait]
impl StepType for Llm {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "llm", label: "LLM", integration: None, trigger: false }
    }

    fn moved_output(&self, step: &Step) -> Option<MovedOutput> {
        let config: Config = step.parse().ok()?;
        (!config.ignore_errors).then(|| Output::of(step).error_ends_run())
    }

    fn traits(&self) -> Traits {
        Traits::default()
    }

    fn implicit_reads(&self, _: &Step, _: &WorkflowDefinition) -> Option<Vec<String>> {
        Some(vec!["request".into()])
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        Ok(Arc::new(LlmNode {
            output: Output::of(step),
            config: step.parse()?,
            llms: Arc::clone(&self.llms),
            streams: Arc::clone(&self.streams),
            limits: self.limits,
        }))
    }
}

struct LlmNode {
    output: Output,
    config: Config,
    llms: Arc<dyn LlmProvider>,
    streams: Arc<dyn DataStreams>,
    limits: StreamLimits,
}

#[async_trait]
impl Node for LlmNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        match self.answer(&ctx.state).await {
            Ok(text) => self.output.done(text),
            Err(error) => self.output.failed_unless(self.config.ignore_errors, &ctx, error),
        }
    }
}

impl LlmNode {
    async fn answer(&self, state: &Object) -> Result<String> {
        let reference = self.config.stream.as_deref().and_then(|key| state.get(key)).and_then(DataRef::of);
        let prompt = || template::text(self.config.user_template.as_deref().unwrap_or("{request}"), state);
        match (reference, self.config.stream_mode) {
            (None, _) => self.ask(prompt()).await,
            (Some(reference), StreamMode::Sample) => {
                let sample = self.sample(&reference).await?;
                self.ask(format!("{}\n\n{}", prompt(), sample_block(&reference, &sample))).await
            }
            (Some(reference), StreamMode::MapReduce) => self.map_reduce(state, &reference).await,
        }
    }

    async fn ask(&self, user: String) -> Result<String> {
        let system = self.config.system_prompt.clone().unwrap_or_default();
        let mut messages = Vec::with_capacity(2);
        if !system.is_empty() {
            messages.push(ChatMessage::new(ChatRole::System, system));
        }
        messages.push(ChatMessage::new(ChatRole::User, user));
        let llm = self.llms.get(self.config.llm_provider.as_deref())?;
        let request = ChatRequest { model: self.config.model.clone(), messages, ..ChatRequest::default() };
        Ok(llm.chat(request).await?.message.content)
    }

    async fn sample(&self, reference: &DataRef) -> Result<Vec<Value>> {
        if reference.shape == DataShape::Value {
            return Ok(vec![records::load(&*self.streams, reference, self.limits.read_all()).await?]);
        }
        let wanted = self.config.sample_records.unwrap_or(5) as usize;
        let mut stream = records::read(&*self.streams, reference).await?;
        let mut sample = Vec::new();
        while sample.len() < wanted {
            match stream.try_next().await? {
                Some(record) => sample.push(record),
                None => break,
            }
        }
        Ok(sample)
    }

    /// Lossy by construction: the combining pass sees the answers, never the
    /// records. One chunk is held in memory at a time.
    async fn map_reduce(&self, state: &Object, reference: &DataRef) -> Result<String> {
        let max_items = self.config.chunk_items.unwrap_or(self.limits.chunk_items) as usize;
        let max_bytes = self.config.chunk_bytes.unwrap_or(self.limits.chunk_bytes) as usize;
        let max_chunks = self.config.max_chunks.unwrap_or(self.limits.max_chunks) as usize;
        let mut records = records::read(&*self.streams, reference).await?;
        let mut state = state.clone();
        state.insert("total_items".into(), json!(reference.items));

        let mut parts = Vec::new();
        let mut chunk: Vec<String> = Vec::new();
        let mut size = 0;
        loop {
            let next = records.try_next().await?.map(|record| record.to_string());
            let fits = next.as_ref().is_some_and(|r| chunk.len() < max_items && size + r.len() <= max_bytes);
            if !fits && !chunk.is_empty() {
                if parts.len() >= max_chunks {
                    tracing::warn!(
                        step = self.output.step,
                        max_chunks,
                        total = reference.items,
                        "map_reduce stopped at max_chunks: the answer covers a prefix only"
                    );
                    break;
                }
                state.insert("chunk".into(), Value::String(format!("[{}]", chunk.join(", "))));
                state.insert("chunk_index".into(), json!(parts.len()));
                let template = self.config.chunk_template.as_deref().unwrap_or(CHUNK_TEMPLATE);
                parts.push(self.ask(template::text(template, &state)).await?);
                chunk.clear();
                size = 0;
            }
            let Some(record) = next else { break };
            size += record.len();
            chunk.push(record);
        }
        if parts.len() < 2 {
            return Ok(parts.pop().unwrap_or_default());
        }
        let joined: Vec<String> = parts.iter().enumerate().map(|(i, part)| format!("[part {i}] {part}")).collect();
        state.insert("parts".into(), Value::String(joined.join("\n\n---\n\n")));
        let template = self.config.reduce_template.as_deref().unwrap_or(REDUCE_TEMPLATE);
        self.ask(template::text(template, &state)).await
    }
}

/// The count comes first and the records are called a sample: a model shown
/// five records without that answers as though five were all there is.
fn sample_block(reference: &DataRef, sample: &[Value]) -> String {
    let body = serde_json::to_string_pretty(sample).map_err(Error::internal).unwrap_or_default();
    let body: String = body.chars().take(SAMPLE_CHARS).collect();
    let caveat = if reference.truncated { " The read was truncated, so even that count is a lower bound." } else { "" };
    let origin = if reference.source_id.is_empty() {
        String::new()
    } else {
        format!(" from {}.{}", reference.source_id, reference.operation)
    };
    format!(
        "DATA: {items} records are available{origin}, totalling {bytes} bytes. They are NOT included here -- far more \
         than fits in this prompt.{caveat}\nBelow are the first {shown} records, as a sample of the shape only. Do not \
         treat them as the whole set, do not count them, and do not draw totals from them; use the stated count of \
         {items} for anything quantitative.\nSAMPLE:\n{body}",
        items = reference.items,
        bytes = reference.bytes,
        shown = sample.len(),
    )
}

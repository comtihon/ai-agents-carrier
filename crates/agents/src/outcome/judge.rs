//! The meta-LLM's opinion of a step's output.

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use carrier_core::ports::{ChatRequest, ChatResponse, Llm, LlmProvider, Usage};
use carrier_core::{Object, Result, Value};
use carrier_expr::{python_str, truthy};
use carrier_steps::MetaLlm;

use super::OutputPolicy;
use crate::tokens::Tokens;

/// Asks a small LLM. Unavailable, out of quota or unclear means "passed": the
/// gate may only ever stop bad output, not the workflow.
#[derive(Clone)]
pub struct Judge {
    pub llm: Arc<dyn LlmProvider>,
    /// `None` = the default provider / its default model.
    pub provider: Option<String>,
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Judgement {
    pub passed: bool,
    pub reason: String,
    /// [`Tokens::plain`].
    pub usage: Option<Value>,
}

fn first_text(value: &Value, keys: &[&str]) -> String {
    let named = keys.iter().filter_map(|k| value.get(*k)).find(|v| truthy(v));
    python_str(named.unwrap_or(value))
}

/// An [`LlmProvider`] that remembers what the answers cost.
struct Metered {
    llm: Arc<dyn LlmProvider>,
    used: Arc<Mutex<Usage>>,
}

struct MeteredLlm {
    llm: Arc<dyn Llm>,
    used: Arc<Mutex<Usage>>,
}

impl LlmProvider for Metered {
    fn get(&self, provider: Option<&str>) -> Result<Arc<dyn Llm>> {
        Ok(Arc::new(MeteredLlm { llm: self.llm.get(provider)?, used: Arc::clone(&self.used) }))
    }

    fn names(&self) -> Vec<String> {
        self.llm.names()
    }
}

#[async_trait]
impl Llm for MeteredLlm {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        let response = self.llm.chat(request).await?;
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        used.input_tokens += response.usage.input_tokens;
        used.output_tokens += response.usage.output_tokens;
        used.cache_read_tokens += response.usage.cache_read_tokens;
        used.cache_write_tokens += response.usage.cache_write_tokens;
        drop(used);
        Ok(response)
    }
}

impl Judge {
    async fn ask(&self, prompt: String, max_tokens: u32) -> Result<(String, Value)> {
        let used = Arc::new(Mutex::new(Usage::default()));
        let metered = Metered { llm: Arc::clone(&self.llm), used: Arc::clone(&used) };
        let llm = MetaLlm::new(Arc::new(metered), self.provider.clone(), self.model.clone());
        let answer = llm.ask(prompt, max_tokens).await?;
        let used = used.lock().unwrap_or_else(PoisonError::into_inner);
        Ok((answer, Tokens::of_call(&used).plain()))
    }

    pub async fn evaluate(&self, policy: &OutputPolicy, output: &Object, task: &Value) -> Judgement {
        let request = first_text(task, &["request", "task", "prompt"]);
        let answer = first_text(&Value::Object(output.clone()), &["result", "answer"]);
        let prompt = prompt(&request, &answer, policy.success.text.as_deref(), policy.fail_criteria.as_deref());
        match self.ask(prompt, 512).await {
            Ok((text, usage)) => {
                let (passed, reason) = decision(&text);
                tracing::info!(step = policy.step_id, passed, reason, "meta-LLM evaluation");
                Judgement { passed, reason, usage: Some(usage) }
            }
            Err(error) => {
                tracing::warn!(step = policy.step_id, %error, "meta-LLM evaluation failed, output passes");
                Judgement { passed: true, reason: "evaluator error, defaulting to pass".into(), usage: None }
            }
        }
    }

    /// Whether a task an agent lost track of is already done, by the outputs
    /// it delivered. False when nobody can tell.
    pub async fn is_complete(&self, input: &Object, outputs: &[Value]) -> bool {
        let done: Vec<String> = outputs.iter().map(|o| python_str(&o["content"])).collect();
        let prompt = format!(
            "Task: {}\n\nOutputs so far:\n{}\n\nIs this task complete? Answer 'complete' or 'incomplete' only.",
            python_str(&Value::Object(input.clone())),
            done.join("\n")
        );
        match self.ask(prompt, 100).await {
            Ok((text, _)) => {
                let text = text.to_lowercase();
                text.contains("complete") && !text.contains("incomplete")
            }
            Err(error) => {
                tracing::warn!(%error, "asking the meta-LLM about a lost task failed");
                false
            }
        }
    }
}

fn decision(text: &str) -> (bool, String) {
    let (mut passed, mut reason) = (true, String::new());
    for line in text.lines().map(str::trim) {
        if let Some(d) = line.strip_prefix("DECISION:") {
            passed = !d.trim().eq_ignore_ascii_case("FAIL");
        } else if let Some(r) = line.strip_prefix("REASON:") {
            reason = r.trim().to_owned();
        }
    }
    (passed, reason)
}

const ANSWER_FORMAT: &str = "Respond with ONLY:\nDECISION: PASS or DECISION: FAIL\nREASON: <one line>";

fn prompt(request: &str, answer: &str, success: Option<&str>, fail: Option<&str>) -> String {
    if success.is_none() && fail.is_none() {
        return format!(
            "You are evaluating whether an AI agent step produced useful output as part of a multi-step automated \
             workflow.\n\nTask context for this step: {request}\n\nAgent output:\n{answer}\n\n\
             IMPORTANT: this agent is ONE step in a larger pipeline. It is NOT expected to complete the entire \
             end-to-end task on its own. A researcher step should produce research/analysis. A planner step should \
             produce a plan. A coder step should produce code changes. Etc.\n\n\
             PASS if the output contains real, substantive content relevant to this step's role (e.g. a researcher \
             step must have actual ticket data, repo URLs, file references — not placeholders like 'pending', \
             'unknown', 'cannot access').\n\
             FAIL if the output is empty, an error/blocker message, fabricated placeholders, or lacks the actual \
             data the step was supposed to gather.\n\
             A researcher that says 'no Jira access' or 'pending ticket data' is a FAIL — it must have real ticket \
             context and real repo info to pass.\n\
             Do NOT fail because the agent did not implement the full end-to-end solution.\n{ANSWER_FORMAT}"
        );
    }
    let line = |label: &str, text: Option<&str>| text.map(|t| format!("{label} criteria: {t}"));
    let criteria: Vec<String> = [line("Success", success), line("Fail", fail)].into_iter().flatten().collect();
    format!(
        "You are evaluating whether an AI agent step produced acceptable output.\n\nOriginal request: {request}\n\n\
         Agent output:\n{answer}\n\n{}\n\nBased on the criteria above, did the agent output PASS or FAIL?\n{ANSWER_FORMAT}",
        criteria.join("\n")
    )
}

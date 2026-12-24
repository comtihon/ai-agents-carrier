use std::collections::BTreeMap;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use carrier_core::ports::{ChatMessage, ChatRequest, ChatRole, Llm};
use carrier_core::{json, Error, Object, Result, Value};

use super::output::adversarial_rows;
use super::prompt::{self, Rejection};
use super::{cache_key, content_hash, fixture_records, hash, script_id, Runner};
use crate::model::{ComputeSpec, GoldenFixture, SheetBinding};

const MAX_REPLY_TOKENS: u32 = 1600;
const MAX_QUESTIONS: usize = 2;
const MAX_OPTIONS: usize = 8;

/// Something the data cannot settle, for the person to answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Question {
    pub question: String,
    pub options: Vec<String>,
}

/// A transform that passed every check. Switched off: compiling is not a
/// person deciding to run it.
#[derive(Debug)]
pub(crate) struct Generated {
    pub compute: ComputeSpec,
    pub golden: GoldenFixture,
    pub attempts: u32,
}

#[derive(Debug)]
pub(crate) enum Outcome {
    Questions(Vec<Question>),
    Done(Box<Generated>),
    /// Out of attempts, or the model is unreachable.
    Failed {
        error: String,
        code: Option<String>,
        attempts: u32,
    },
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Reply {
    code: Value,
    rationale: Value,
    needs: Value,
}

/// The JSON object of a reply, however the model wrapped it.
fn parse_reply(text: &str) -> Result<Reply> {
    let object = text.find('{').zip(text.rfind('}')).and_then(|(start, end)| text.get(start..=end));
    let Some(object) = object else {
        return Err(Error::Invalid(
            "the model did not reply with a JSON object containing either 'code' or 'needs'".into(),
        ));
    };
    serde_json::from_str(object).map_err(|e| Error::Invalid(format!("the model's reply is not valid JSON: {e}")))
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        other => carrier_expr::python_str(other).trim().to_owned(),
    }
}

fn questions(needs: &Value) -> Vec<Question> {
    let entries = needs.as_array().into_iter().flatten().filter_map(Value::as_object);
    let question = |entry: &Object| {
        let options = entry.get("options").and_then(Value::as_array).into_iter().flatten();
        Question {
            question: entry.get("question").map(text).unwrap_or_default(),
            options: options.map(text).filter(|o| !o.is_empty()).take(MAX_OPTIONS).collect(),
        }
    };
    entries.map(question).filter(|q| !q.question.is_empty()).take(MAX_QUESTIONS).collect()
}

/// Have a model write the transform of `binding`. Each refusal goes back to it
/// word for word; after the last attempt nothing looser is tried.
pub(crate) async fn generate(
    runner: &Runner<'_>,
    llm: &dyn Llm,
    binding: &SheetBinding,
    instruction: &str,
    answers: &BTreeMap<String, String>,
    sample: &[Vec<Value>],
    params: &Object,
) -> Result<Outcome> {
    let model = &runner.policy.model;
    let rows = adversarial_rows(&binding.schema.headers, sample);
    let records = fixture_records(binding, &rows);
    let mut rejection: Option<Rejection> = None;
    let max_attempts = runner.policy.max_attempts.max(1);

    for attempt in 1..=max_attempts {
        let request = ChatRequest {
            model: Some(model.clone()).filter(|m| !m.is_empty()),
            messages: vec![
                ChatMessage::new(ChatRole::System, prompt::system()),
                ChatMessage::new(
                    ChatRole::User,
                    prompt::user(binding, instruction, answers, sample, params, rejection.as_ref()),
                ),
            ],
            max_tokens: Some(MAX_REPLY_TOKENS),
            ..ChatRequest::default()
        };
        let answer = match llm.chat(request).await {
            Ok(answer) => answer.message.content,
            Err(error) => {
                let error = format!("the model could not be reached: {error}");
                return Ok(Outcome::Failed { error, code: None, attempts: attempt });
            }
        };
        let previous = rejection.take().and_then(|r| r.code);
        let reply = match parse_reply(&answer) {
            Ok(reply) => reply,
            Err(error) => {
                rejection = Some(Rejection { reason: error.to_string(), code: previous });
                continue;
            }
        };
        let code = reply.code.as_str().unwrap_or_default().to_owned();
        if code.trim().is_empty() {
            let asked = questions(&reply.needs);
            // Only the first reply may ask; later it would never end.
            if attempt == 1 && !asked.is_empty() {
                return Ok(Outcome::Questions(asked));
            }
            let reason = if asked.is_empty() {
                "the reply carried no 'code'"
            } else {
                "You asked for clarification again after the answers were supplied. Use the answers above and return code."
            };
            rejection = Some(Rejection { reason: reason.to_owned(), code: previous });
            continue;
        }
        let output = match runner.verify(&code, binding, &records, params).await {
            Ok(output) => output,
            Err(Error::Invalid(reason)) => {
                tracing::info!(binding = %binding.name, attempt, reason, "generated transform refused");
                rejection = Some(Rejection { reason, code: Some(code) });
                continue;
            }
            Err(error) => return Err(error),
        };
        let compute = ComputeSpec {
            script_id: script_id(&code),
            content_hash: content_hash(&code),
            output_shape: binding.compute.as_ref().map(|c| c.output_shape).unwrap_or_default(),
            rationale: text(&reply.rationale).chars().take(300).collect(),
            cache_key: cache_key(instruction, answers, &binding.schema.fingerprint, model),
            code,
            ..ComputeSpec::default()
        };
        let golden = GoldenFixture {
            input_hash: hash(&json!(rows)),
            output_hash: hash(&output),
            input_rows: rows,
            output,
            verified_at: Some(Utc::now()),
        };
        return Ok(Outcome::Done(Box::new(Generated { compute, golden, attempts: attempt })));
    }
    let last = rejection.unwrap_or_default();
    Ok(Outcome::Failed { error: last.reason, code: last.code, attempts: max_attempts })
}

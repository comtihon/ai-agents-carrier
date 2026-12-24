use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use carrier_core::ports::{ChatMessage, ChatRequest, ChatRole, LlmProvider, Usage};
use carrier_core::{Error, Result, Value};
use carrier_net::mask::mask_text;
use regex::Regex;

use super::{prompt, schema, Check, MetaAgent, MetaDecision, MetaError, MetaView};
use crate::text::shorten;

/// Thinking counts, too, and an answer that is cut off is not JSON.
const MAX_TOKENS: u32 = 16_000;

/// How often an answer that cannot be applied is sent back with its problems.
const REPAIRS: usize = 2;

/// How a decision that asks a person starts, where nobody can be asked.
pub(crate) const NOBODY_ANSWERS: &str = "ask_human: nobody answers";

/// The meta-agent as a model that answers in JSON, held to the schema of a
/// decision where its provider can do that. An answer that cannot be applied is
/// sent back with its problems, [`REPAIRS`] times.
pub struct LlmMetaAgent {
    pub llms: Arc<dyn LlmProvider>,
    /// `None` = the default provider / its default model.
    pub provider: Option<String>,
    pub model: Option<String>,
}

impl LlmMetaAgent {
    /// `schema` is taken away when the provider or the model refuses it.
    async fn ask(&self, system: &str, user: String, schema: &mut Option<Value>, usage: &mut Usage) -> Result<String> {
        let mut request = ChatRequest {
            model: self.model.clone(),
            messages: vec![ChatMessage::new(ChatRole::System, system), ChatMessage::new(ChatRole::User, user)],
            max_tokens: Some(MAX_TOKENS),
            response_schema: schema.clone(),
            ..ChatRequest::default()
        };
        let llm = self.llms.get(self.provider.as_deref())?;
        let answer = match llm.chat(request.clone()).await {
            Err(Error::Invalid(problem)) if schema.is_some() => {
                tracing::warn!(problem, "the meta-agent's request was refused, asking without a schema");
                (*schema, request.response_schema) = (None, None);
                llm.chat(request).await?
            }
            answer => answer?,
        };
        usage.input_tokens += answer.usage.input_tokens;
        usage.output_tokens += answer.usage.output_tokens;
        usage.cache_read_tokens += answer.usage.cache_read_tokens;
        usage.cache_write_tokens += answer.usage.cache_write_tokens;
        Ok(answer.message.content)
    }
}

#[async_trait]
impl MetaAgent for LlmMetaAgent {
    async fn decide(&self, view: MetaView<'_>, check: Check<'_>, usage: &mut Usage) -> Result<MetaDecision, MetaError> {
        let bypass = view.config.bypass();
        let (system, user) = (prompt::system(bypass), prompt::view(&view));
        let mut schema = Some(schema::decision(bypass));
        let mut next = user.clone();
        let mut repairs = 0;
        loop {
            let answer = self.ask(&system, next, &mut schema, usage).await?;
            let problems = match parse(&answer) {
                Ok(decision) => match check(&decision) {
                    problems if problems.is_empty() => return Ok(decision),
                    problems => problems,
                },
                Err(problem) => vec![format!("answer is not valid JSON for the schema: {problem}")],
            };
            // Masked as a whole: a secret cut in two would not be recognized.
            let (said, why) = (shorten(&mask_text(&answer), 500), mask_text(&problems.join("; ")));
            tracing::warn!(answer = said, problems = why, repairs, "the meta-agent's answer cannot be applied");
            if repairs == REPAIRS {
                let problems = problems.join("; ");
                return Err(MetaError::Invalid(format!("meta-agent answer still invalid after repair: {problems}")));
            }
            repairs += 1;
            next = if repairs > 1 && problems.iter().any(|p| p.starts_with(NOBODY_ANSWERS)) {
                format!(
                    "{user}\n\nNobody answers in bypass mode. If you truly need a human, use needs_human with a clear \
                     question. Otherwise decide yourself with your best judgement."
                )
            } else {
                format!(
                    "{user}\n\nYour previous answer:\n{}\n\nIt was rejected for these reasons:\n- {}\n\nAnswer again, \
                     fixing every problem.",
                    shorten(&answer, 8000),
                    problems.join("\n- ")
                )
            };
        }
    }
}

static FENCE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?is)```(?:json)?\s*(.*?)```").ok());

/// The decision in an answer: fenced, bare, or with words around it.
fn parse(answer: &str) -> Result<MetaDecision, serde_json::Error> {
    let fenced = FENCE.as_ref().and_then(|fence| fence.captures(answer)?.get(1));
    let text = fenced.map_or(answer, |m| m.as_str()).trim();
    let value: Value = serde_json::from_str(text).or_else(|error| {
        // A prompt inside the JSON may contain a fence of its own.
        let inside = |text: &str| Some(text.get(text.find('{')?..=text.rfind('}')?)?.to_owned());
        let candidates = [inside(text), inside(answer)];
        candidates.into_iter().flatten().find_map(|c| serde_json::from_str(&c).ok()).ok_or(error)
    })?;
    serde_json::from_value(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::ActionKind;

    #[test]
    fn answers_are_found_in_any_wrapping() {
        let bare = r#"{"summary": "s", "actions": [{"kind": "finish", "text": "see ```x``` there"}]}"#;
        for answer in [bare.to_owned(), format!("Sure!\n```json\n{bare}\n```"), format!("I decided: {bare} Good luck")]
        {
            let decision = parse(&answer).unwrap();
            assert_eq!((decision.summary.as_str(), decision.actions[0].kind), ("s", ActionKind::Finish), "{answer}");
        }
        for answer in ["", "no", "{", r#"{"actions": [{"kind": "dance"}]}"#, "[]]"] {
            assert!(parse(answer).is_err(), "{answer}");
        }
    }
}

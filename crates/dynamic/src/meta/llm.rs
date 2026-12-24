use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use carrier_core::ports::{ChatMessage, ChatRequest, ChatRole, LlmProvider, Usage};
use carrier_core::{Result, Value};
use regex::Regex;

use super::{prompt, Check, MetaAgent, MetaDecision, MetaError, MetaView};
use crate::text::shorten;

const MAX_TOKENS: u32 = 8192;

/// How a decision that asks a person starts, where nobody can be asked.
pub(crate) const NOBODY_ANSWERS: &str = "ask_human: nobody answers";

/// The meta-agent as a model that answers in JSON. An answer that cannot be
/// applied is sent back once with its problems.
pub struct LlmMetaAgent {
    pub llms: Arc<dyn LlmProvider>,
    /// `None` = the default provider / its default model.
    pub provider: Option<String>,
    pub model: Option<String>,
}

impl LlmMetaAgent {
    async fn ask(&self, system: &str, user: String, usage: &mut Usage) -> Result<String> {
        let request = ChatRequest {
            model: self.model.clone(),
            messages: vec![ChatMessage::new(ChatRole::System, system), ChatMessage::new(ChatRole::User, user)],
            max_tokens: Some(MAX_TOKENS),
            ..ChatRequest::default()
        };
        let answer = self.llms.get(self.provider.as_deref())?.chat(request).await?;
        usage.input_tokens += answer.usage.input_tokens;
        usage.output_tokens += answer.usage.output_tokens;
        Ok(answer.message.content)
    }
}

#[async_trait]
impl MetaAgent for LlmMetaAgent {
    async fn decide(&self, view: MetaView<'_>, check: Check<'_>, usage: &mut Usage) -> Result<MetaDecision, MetaError> {
        let bypass = view.config.bypass();
        let (system, user) = (prompt::system(bypass), prompt::view(&view));
        let mut answer = self.ask(&system, user.clone(), usage).await?;
        let (mut repaired, mut reminded) = (false, false);
        loop {
            let problems = match parse(&answer) {
                Ok(decision) => match check(&decision) {
                    problems if problems.is_empty() => return Ok(decision),
                    problems => problems,
                },
                Err(problem) => vec![format!("answer is not valid JSON for the schema: {problem}")],
            };
            let next = if !repaired {
                repaired = true;
                format!(
                    "{user}\n\nYour previous answer:\n{}\n\nIt was rejected for these reasons:\n- {}\n\nAnswer again, \
                     fixing every problem.",
                    shorten(&answer, 8000),
                    problems.join("\n- ")
                )
            } else if !reminded && problems.iter().any(|p| p.starts_with(NOBODY_ANSWERS)) {
                // Worth a turn of its own: failing here would drop finished work.
                reminded = true;
                format!(
                    "{user}\n\nNobody answers in bypass mode. If you truly need a human, use needs_human with a clear \
                     question. Otherwise decide yourself with your best judgement."
                )
            } else {
                let problems = problems.join("; ");
                return Err(MetaError::Invalid(format!("meta-agent answer still invalid after repair: {problems}")));
            };
            tracing::info!(?problems, "the meta-agent's answer cannot be applied, asking again");
            answer = self.ask(&system, next, usage).await?;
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

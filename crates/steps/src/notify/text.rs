//! Fitting run data into chat messages.

use std::sync::LazyLock;

use carrier_core::{Object, Value};
use futures::future::BoxFuture;
use futures::FutureExt;
use regex::Regex;

use crate::meta_llm::MetaLlm;
use crate::template;

/// Slack refuses a longer block text; leaves room for the truncation mark.
pub const BLOCK_TEXT_LIMIT: usize = 2900;
const SUMMARY_TARGET: usize = 2600;
const SUMMARY_INPUT: usize = 20_000;

pub fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let kept: String = text.chars().take(limit).collect();
    format!("{kept}\n…(truncated)")
}

/// Render a message payload. Texts of Slack blocks (`{type: mrkdwn, text}`)
/// that are too long are summarised by `llm`, or cut without one.
pub fn render_payload<'a>(value: &'a Value, state: &'a Object, llm: Option<&'a MetaLlm>) -> BoxFuture<'a, Value> {
    async move {
        match value {
            Value::String(text) => Value::String(template::text(text, state)),
            Value::Array(items) => {
                let mut rendered = Vec::with_capacity(items.len());
                for item in items {
                    rendered.push(render_payload(item, state, llm).await);
                }
                Value::Array(rendered)
            }
            Value::Object(map) => {
                let is_block_text = matches!(map.get("type").and_then(Value::as_str), Some("mrkdwn" | "plain_text"));
                let mut rendered = Object::new();
                for (key, value) in map {
                    let mut item = render_payload(value, state, llm).await;
                    if let (true, "text", Value::String(text)) = (is_block_text, key.as_str(), &item) {
                        item = Value::String(fit_block(text, llm).await);
                    }
                    rendered.insert(key.clone(), item);
                }
                Value::Object(rendered)
            }
            other => other.clone(),
        }
    }
    .boxed()
}

async fn fit_block(text: &str, llm: Option<&MetaLlm>) -> String {
    if text.chars().count() <= BLOCK_TEXT_LIMIT {
        return text.to_owned();
    }
    let Some(llm) = llm else { return truncate(text, BLOCK_TEXT_LIMIT) };
    let input: String = text.chars().take(SUMMARY_INPUT).collect();
    let prompt = format!(
        "Cut text below to fit Slack block. HARD LIMIT: {SUMMARY_TARGET} chars. Not a target — a wall.\nKeep: \
         headers, key names/IDs/files/numbers, bullets.\nDrop: prose, repetition, detail.\nWrite caveman-style: drop \
         articles/filler words, short fragments ok, keep technical terms exact.\nLength beats completeness. Cut \
         harder if unsure.\nOutput: summary only. No preamble, no fences.\n\nTEXT:\n{input}"
    );
    match llm.ask(prompt, 1024).await {
        Ok(summary) if !summary.trim().is_empty() => truncate(summary.trim(), BLOCK_TEXT_LIMIT),
        Ok(_) => truncate(text, BLOCK_TEXT_LIMIT),
        Err(error) => {
            tracing::warn!(%error, "cannot summarise a chat message; it is cut instead");
            truncate(text, BLOCK_TEXT_LIMIT)
        }
    }
}

/// `**bold**` in Slack's own markup.
pub fn to_mrkdwn(text: &str) -> String {
    static BOLD: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?s)\*\*(.+?)\*\*").ok());
    BOLD.as_ref().map_or_else(|| text.to_owned(), |bold| bold.replace_all(text, "*$1*").into_owned())
}

/// Numbered lines; a question that brings its own number keeps it.
pub fn numbered(questions: &[String]) -> String {
    let lines = questions.iter().enumerate().map(|(index, question)| {
        let question = to_mrkdwn(question);
        if split_number(&question).is_some() {
            question
        } else {
            format!("{}. {question}", index + 1)
        }
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// The text after a leading `1.` or `1)`.
pub fn split_number(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = (rest.len() < line.len()).then_some(rest)?;
    let rest = rest.strip_prefix(['.', ')'])?;
    rest.starts_with(char::is_whitespace).then(|| rest.trim_start())
}

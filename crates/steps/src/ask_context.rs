use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::interrupt::{Resume, Waiting};
use carrier_core::ports::{ChatAddon, Notifier, Suspension};
use carrier_core::step::{BuildContext, MovedOutput, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError};
use serde::Deserialize;

use crate::notify::split_number;
use crate::outcome::{Outcome, Output};
use crate::{fields, template};

/// What the UI of carrier 1.x left around the answers.
const MOVED: [&str; 7] =
    ["corrections", "approved", "reason", "approver_name", "approver_id", "approver_source", "decided_at"];

/// `ask_context`: suspends the run until a person answers questions.
pub struct AskContext {
    notifier: Arc<dyn Notifier>,
}

impl AskContext {
    pub fn new(notifier: Arc<dyn Notifier>) -> Self {
        Self { notifier }
    }
}

#[derive(Debug, Deserialize)]
struct Config {
    /// State key holding the questions; wins over `questions`.
    #[serde(default, deserialize_with = "fields::text")]
    questions_key: Option<String>,
    #[serde(default)]
    questions: Option<Vec<String>>,
    #[serde(default, deserialize_with = "fields::text")]
    slack_channel: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    slack_payload: Option<String>,
}

#[async_trait]
impl StepType for AskContext {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "ask_context", label: "Ask Context", integration: None, trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits { uncounted: true, ..Traits::default() }
    }

    fn moved_output(&self, step: &Step) -> Option<MovedOutput> {
        let key = output(step).key;
        let note = format!(
            "which is not stored any more: '{key}' holds only the answers, by the index of their question: write \
             {key}['0'] in a condition or script and {{{key}.0}} in a template. Who answered is not stored"
        );
        Some(MovedOutput { key, fields: &MOVED, note })
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let config: Config = step.parse()?;
        Ok(Arc::new(AskContextNode {
            output: output(step),
            addon: ChatAddon {
                slack_notifications: true,
                slack_channel: config.slack_channel.clone(),
                slack_payload: config.slack_payload.clone(),
            },
            config,
            notifier: Arc::clone(&self.notifier),
        }))
    }
}

fn output(step: &Step) -> Output {
    Output::or(step, format!("{}_answers", step.id))
}

struct AskContextNode {
    output: Output,
    addon: ChatAddon,
    config: Config,
    notifier: Arc<dyn Notifier>,
}

#[async_trait]
impl Node for AskContextNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        match Resume::of(&ctx)? {
            None => {
                let questions = self.questions(&ctx.state);
                let at = Suspension::of(&ctx);
                let update = self.notifier.questions(at, &self.addon, &questions).await;
                Ok(Waiting::Questions(questions).suspend_with(update, None))
            }
            Some(Resume::Answers { answers }) => self.output.done(answers),
            Some(_) => Err(NodeError::Fatal(format!("step '{}' waits for answers, not for a decision", ctx.node))),
        }
    }
}

impl AskContextNode {
    fn questions(&self, state: &Object) -> Vec<String> {
        let Some(key) = &self.config.questions_key else {
            return self.config.questions.iter().flatten().map(|q| template::text(q, state)).collect();
        };
        match state.get(key) {
            Some(Value::String(text)) => parse_questions(text),
            Some(Value::Array(items)) => items.iter().map(carrier_expr::python_str).collect(),
            _ => Vec::new(),
        }
    }
}

/// The questions in a text an LLM wrote. Two or more numbered lines are the
/// questions and anything around them is preamble; otherwise every line is one.
pub fn parse_questions(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let numbered: Vec<String> = lines.iter().filter_map(|line| split_number(line)).map(str::to_owned).collect();
    if numbered.len() >= 2 {
        return numbered;
    }
    lines.into_iter().map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::parse_questions;

    #[test]
    fn a_preamble_before_numbered_questions_is_dropped() {
        for (text, expected) in [
            ("Please clarify:\n1. Which repo?\n2) Which branch?", vec!["Which repo?", "Which branch?"]),
            ("Which repo?\n\n  Which branch?", vec!["Which repo?", "Which branch?"]),
            ("Intro\n1. Only one", vec!["Intro", "1. Only one"]),
            ("", vec![]),
        ] {
            assert_eq!(parse_questions(text), expected, "{text}");
        }
    }
}

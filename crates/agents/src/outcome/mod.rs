//! Whether an agent step achieved what it was asked to, and what of the
//! agent's output becomes workflow state.
//!
//! The rules decide without an LLM: a turn cut short, the agent's own report,
//! no output, `success_criteria`, missing fields. The meta-LLM ([`Judge`]) is
//! an optional gate on top and never fails a step by being unavailable.

mod criteria;
mod extract;
mod judge;
mod status;

use carrier_core::{json, Error, Object, Value};
use carrier_expr::python_str;

pub use criteria::{is_blank, Criteria};
pub use extract::{extract_fields, has_expected_fields};
pub use judge::{Judge, Judgement};
pub use status::{extract_report, result_protocol, strip_status_lines, Report};

use crate::failure::{AgentError, Unmet};
use crate::text::clip;

/// Stop reasons of an ACP turn that ended before the agent was done.
const FAILED_STOP_REASONS: [&str; 3] = ["refusal", "max_tokens", "max_turn_requests"];

/// Keys a runtime adds next to the answer; none of them is the answer.
const META_KEYS: [&str; 6] =
    ["token_usage", "meta_token_usage", "workspace", "workspace_s3_path", "stop_reason", "step_status"];

/// How a step reads its agent's output.
#[derive(Debug, Clone, Default)]
pub struct OutputPolicy {
    pub step_id: String,
    /// Agent key → workflow key.
    pub mapping: Vec<(String, String)>,
    pub output_key: Option<String>,
    pub success: Criteria,
    pub fail_criteria: Option<String>,
}

/// The result of reading an agent's output.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// The state update of the finished step.
    Done(Object),
    /// The agent stopped to ask.
    Questions(Vec<String>),
}

impl OutputPolicy {
    /// Fields the agent is told to return.
    pub fn fields(&self) -> impl Iterator<Item = &str> {
        self.mapping.iter().map(|(agent_key, _)| agent_key.as_str())
    }

    /// Fields the step cannot do without: `success_criteria.required`, else
    /// every mapped one.
    pub fn required(&self) -> Vec<&str> {
        match &self.success.required {
            Some(keys) => keys.iter().map(String::as_str).collect(),
            None => self.fields().collect(),
        }
    }

    /// Read an agent's final output. `task` is what the agent was asked, for
    /// the meta-LLM; without a `judge` only the rules decide.
    pub async fn read(&self, mut output: Object, task: &Value, judge: Option<&Judge>) -> Result<Verdict, AgentError> {
        let mut report = extract_report(&mut output);
        let fields: Vec<&str> = self.fields().collect();
        if let Some(parsed) = extract::from_result(&output, &fields) {
            output.remove("result");
            for (key, value) in parsed {
                output.insert(key, value);
            }
            match extract_report(&mut output) {
                Report::Silent => {}
                structured => report = structured,
            }
        }
        let sufficient = output.get("context_sufficient").is_none_or(carrier_expr::truthy);
        if let (false, Some(Value::Array(questions))) = (sufficient, output.get("questions")) {
            if !questions.is_empty() {
                return Ok(Verdict::Questions(questions.iter().map(python_str).collect()));
            }
        }
        if let Some(reason) = self.rule_violation(&output, &report) {
            let needs_human = matches!(report, Report::NeedsHuman(_));
            let silent = matches!(report, Report::NeedsHuman(None));
            let reply = output.get("result").filter(|reply| silent && !is_blank(reply)).map(python_str);
            return Err(Unmet { needs_human, reply, ..self.unmet(reason, &output, None) }.into());
        }
        let judgement = match judge {
            Some(judge) => Some(judge.evaluate(self, &output, task).await),
            None => None,
        };
        let usage = judgement.as_ref().and_then(|j| j.usage.as_ref());
        if let Some(failed) = judgement.as_ref().filter(|j| !j.passed) {
            return Err(self.rejected(failed.reason.clone(), failed.reason.clone(), &output, usage).into());
        }
        self.check_fields(&output, sufficient, usage)?;
        let mut update = self.map(&output);
        self.add_usage(&mut update, &output, usage);
        if let Some(workspace @ Value::Object(_)) = output.get("workspace") {
            update.insert(format!("_workspace_{}", self.step_id), workspace.clone());
        }
        if let Some(j) = judgement {
            update.insert("_meta_llm_result".into(), json!({ "passed": true, "reason": j.reason }));
        }
        Ok(Verdict::Done(update))
    }

    /// Why the step failed by the rules that need no output contract.
    fn rule_violation(&self, output: &Object, report: &Report) -> Option<String> {
        let because = |r: &Option<String>| r.clone().unwrap_or_else(|| "no reason given".into());
        if let Some(stop) =
            output.get("stop_reason").and_then(Value::as_str).filter(|s| FAILED_STOP_REASONS.contains(s))
        {
            return Some(format!("the agent's turn ended with stop reason '{stop}' before it finished"));
        }
        match report {
            Report::NeedsHuman(reason) => return Some(format!("the agent needs a person: {}", because(reason))),
            Report::Failed(reason) => return Some(format!("the agent reported failure: {}", because(reason))),
            Report::Ok | Report::Silent => {}
        }
        if output.iter().filter(|(k, _)| !META_KEYS.contains(&k.as_str())).all(|(_, v)| is_blank(v)) {
            return Some("the agent produced no output".into());
        }
        let problems = self.success.violations(output);
        (!problems.is_empty()).then(|| format!("success_criteria not met: {}", problems.join("; ")))
    }

    /// The output contract: mapped fields are there, and no error stands in
    /// for the answer.
    fn check_fields(&self, output: &Object, sufficient: bool, judged: Option<&Value>) -> Result<(), AgentError> {
        let id = &self.step_id;
        let result = output.get("result").filter(|v| !is_blank(v));
        let usage = output.get("token_usage").cloned().unwrap_or_else(|| json!({}));
        let matched = self.mapping.is_empty() || self.fields().any(|k| output.contains_key(k));
        if !matched && !output.contains_key("context_sufficient") {
            let Some(result) = result else {
                let tokens = usage["output_tokens"].as_u64().unwrap_or(0);
                let why = if tokens > 100 {
                    format!(
                        "Token usage suggests agent worked ({tokens} output tokens) but hit max iterations or \
                         context limit before producing structured output. "
                    )
                } else {
                    "Agent may not have run successfully. ".to_owned()
                };
                let message =
                    format!("[step '{id}'] Agent returned no usable output. {why}Token usage: {}", python_str(&usage));
                return Err(Error::Upstream(message).into());
            };
            let said = python_str(result);
            let said = clip(&said, 5000);
            let expected = python_str(&json!(self.fields().collect::<Vec<_>>()));
            let message = format!(
                "Agent returned unstructured output — expected fields {expected} not found. Agent said: {said}"
            );
            let reason = format!("Agent returned plain text instead of structured output. Agent said: {said}");
            return Err(self.rejected(message, reason, output, judged).into());
        }
        if sufficient {
            let missing: Vec<&str> = self.required().into_iter().filter(|k| !output.contains_key(*k)).collect();
            if !missing.is_empty() {
                let reason = format!("the agent's output is missing required field(s) {}", python_str(&json!(missing)));
                return Err(self.unmet(reason, output, judged).into());
            }
        }
        match output.get("error").filter(|e| carrier_expr::truthy(e)) {
            Some(error) if result.is_none() => Err(Error::Upstream(format!(
                "[step '{id}'] Agent reported error: {}. Token usage: {}",
                python_str(error),
                python_str(&usage)
            ))
            .into()),
            _ => Ok(()),
        }
    }

    fn unmet(&self, reason: String, output: &Object, judged: Option<&Value>) -> Unmet {
        let mut mapped = self.partial(output);
        self.add_usage(&mut mapped, output, judged);
        Unmet { message: format!("[step '{}'] {reason}", self.step_id), reason, mapped, ..Unmet::default() }
    }

    fn rejected(&self, message: String, reason: String, output: &Object, judged: Option<&Value>) -> Unmet {
        Unmet { message, rejected: true, ..self.unmet(reason, output, judged) }
    }

    fn mapped(&self, output: &Object) -> Object {
        let pairs = self.mapping.iter().filter_map(|(from, to)| Some((to.clone(), output.get(from)?.clone())));
        pairs.collect()
    }

    /// What of a failed agent's output still maps to workflow state.
    fn partial(&self, output: &Object) -> Object {
        match (&self.output_key, output.get("result")) {
            _ if !self.mapping.is_empty() => self.mapped(output),
            (Some(key), Some(result)) => Object::from_iter([(key.clone(), result.clone())]),
            _ => Object::new(),
        }
    }

    fn map(&self, output: &Object) -> Object {
        if !self.mapping.is_empty() {
            return self.mapped(output);
        }
        let Some(key) = &self.output_key else { return output.clone() };
        let value = match output.get("result") {
            Some(result) => result.clone(),
            None if output.len() == 1 => output.values().next().cloned().unwrap_or_default(),
            None => Value::Object(output.clone()),
        };
        Object::from_iter([(key.clone(), value)])
    }

    /// The agent's, its own meta-LLM's and the judge's tokens, in three
    /// buckets that are never added up.
    fn add_usage(&self, update: &mut Object, output: &Object, judged: Option<&Value>) {
        let buckets = [
            (format!("_agent_token_usage_{}", self.step_id), output.get("token_usage")),
            (format!("_meta_token_usage_{}", self.step_id), output.get("meta_token_usage")),
            ("_judge_token_usage".to_owned(), judged),
        ];
        for (key, usage) in buckets {
            if let Some(usage) = usage.filter(|u| carrier_expr::truthy(u)) {
                update.insert(key, usage.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests;

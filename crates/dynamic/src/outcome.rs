//! What comes back from an attempt.

use carrier_agents::limits::UsageLimit;
use carrier_core::{Object, Value};
use carrier_expr::{python_str, truthy};
use serde::{Deserialize, Serialize};

use crate::proposal;
use crate::solution;
use crate::text::shorten;

// Agents told to return every field write these when they have nothing to say.
const NOTHING: [&str; 11] = ["", "none", "null", "nil", "n/a", "na", "no", "-", "nothing", "not needed", "false"];

pub(crate) fn says_nothing(text: &str) -> bool {
    NOTHING.contains(&text.trim().to_lowercase().trim_matches('.'))
}

/// A field of an agent's output as text, if there is something in it.
pub(crate) fn text_of(output: Option<&Object>, field: &str) -> Option<String> {
    let value = output?.get(field).filter(|v| truthy(v))?;
    Some(python_str(value).trim().to_owned()).filter(|t| !t.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Pass,
    Fail,
    /// Neither word.
    Unclear,
    None,
}

/// What a validator decided.
pub(crate) fn verdict_of(output: Option<&Object>) -> Verdict {
    let verdict = output.and_then(|o| o.get("verdict")).filter(|v| !v.is_null()).map(python_str);
    let verdict = verdict.map(|v| v.trim().to_lowercase()).filter(|v| !v.is_empty());
    match verdict.as_deref() {
        None => Verdict::None,
        Some("fail" | "failed" | "reject" | "rejected" | "no") => Verdict::Fail,
        Some("pass" | "passed" | "approve" | "approved" | "accept" | "accepted" | "ok" | "yes" | "true") => {
            Verdict::Pass
        }
        Some(_) => Verdict::Unclear,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeStatus {
    Finished,
    #[default]
    Failed,
    NeedsInput,
}

/// An account an agent used is out of quota.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Spent {
    pub key: String,
    pub limit: UsageLimit,
}

/// How an attempt ended. Stored on its job run, so that a restart between the
/// end of the agent and the next look at the plan loses nothing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobOutcome {
    pub status: OutcomeStatus,
    pub output: Option<Object>,
    pub error: Option<String>,
    pub questions: Vec<String>,
    /// Messages the agent never took: the job runs again with them.
    pub unread: Vec<String>,
    pub spent: Option<Spent>,
    /// Only a person can fix the failure.
    pub needs_human: bool,
    /// Where the agent stopped to ask; the next attempt goes on from there.
    pub checkpoint: Option<Value>,
}

impl JobOutcome {
    pub fn finished(output: Object) -> Self {
        Self { status: OutcomeStatus::Finished, output: Some(output), ..Self::default() }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self { error: Some(error.into()), ..Self::default() }
    }

    pub fn asks(questions: Vec<String>, checkpoint: Option<Value>) -> Self {
        Self { status: OutcomeStatus::NeedsInput, questions, checkpoint, ..Self::default() }
    }

    pub(crate) fn text(&self, field: &str) -> Option<String> {
        text_of(self.output.as_ref(), field)
    }

    /// A validator's `verdict` turns the work down.
    pub(crate) fn turned_down(&self) -> bool {
        verdict_of(self.output.as_ref()) == Verdict::Fail
    }

    /// `outside_change`: why no commit of the job can help.
    pub(crate) fn outside_change(&self) -> Option<String> {
        // A bare `true` gives no reason.
        self.text("outside_change").filter(|why| !says_nothing(why) && !why.eq_ignore_ascii_case("true"))
    }

    /// `proposed_change`: edits in files the job may not push.
    pub(crate) fn proposed_change(&self) -> Result<Option<Value>, String> {
        self.output.as_ref().and_then(|o| o.get("proposed_change")).map_or(Ok(None), proposal::read)
    }

    /// `proposed_solution`: how to go on once a person agrees.
    pub(crate) fn proposed_solution(&self) -> Option<Value> {
        solution::read(self.output.as_ref()?.get("proposed_solution")?)
    }

    /// `handback_to`: a list, or names separated by commas.
    pub(crate) fn handback(&self) -> Vec<String> {
        let names: Vec<String> = match self.output.as_ref().and_then(|o| o.get("handback_to")) {
            Some(Value::String(names)) => names.split([',', ';']).map(str::to_owned).collect(),
            Some(Value::Array(names)) => names.iter().map(python_str).collect(),
            _ => Vec::new(),
        };
        names.into_iter().map(|n| n.trim().to_owned()).filter(|n| !n.is_empty()).collect()
    }

    /// `delegate`: what the agent wants to know from others.
    pub(crate) fn help_request(&self) -> Option<String> {
        let request = match self.output.as_ref()?.get("delegate").filter(|v| truthy(v))? {
            Value::Object(fields) => match fields.get("request").filter(|v| truthy(v)) {
                Some(request) => python_str(request),
                None => Value::Object(fields.clone()).to_string(),
            },
            other => python_str(other).trim().to_owned(),
        };
        (!says_nothing(&request)).then_some(request)
    }

    /// The reason the agent reported for asking for a person, if it is one.
    fn stated_reason(&self) -> Option<&str> {
        let error = self.error.as_deref().unwrap_or_default().trim();
        let reason = error.strip_prefix("the agent needs a person:").unwrap_or(error);
        (!says_nothing(reason) && !error.ends_with("no reason given")).then_some(error)
    }

    /// Agents often explain it in their output rather than in the reason.
    fn explained(&self) -> Option<String> {
        let output = self.output.as_ref()?;
        let request = self.help_request().and_then(|request| prose(&request.into()));
        request.or_else(|| output.get("summary").and_then(prose))
    }

    /// It asks for a person and does not say what for: an answer nobody can use.
    pub(crate) fn asks_without_reason(&self) -> bool {
        self.needs_human && self.stated_reason().is_none() && self.explained().is_none()
    }

    /// Why a person is needed.
    pub(crate) fn human_reason(&self) -> String {
        if let Some(reason) = self.stated_reason() {
            return reason.to_owned();
        }
        let result = || self.output.as_ref().and_then(last_words);
        match (self.explained(), result()) {
            (Some(detail), _) => format!("the agent needs a person: {}", shorten(&detail, 4000)),
            (None, Some(result)) => format!("the agent needs a person and did not say why. Its last result: {result}"),
            (None, None) => "the agent needs a person. It did not say why and returned no result".into(),
        }
    }
}

/// What an agent's output says to a person, who may read it in public: only
/// fields for that, and of these no data and no blocks of code.
pub(crate) fn last_words(output: &Object) -> Option<String> {
    let said = ["feedback", "outside_change", "summary", "result"].iter().find_map(|field| prose(output.get(*field)?));
    let verdict = output.get("verdict").and_then(prose).filter(|verdict| verdict.chars().count() <= 40);
    match (verdict, said) {
        (Some(verdict), Some(said)) => Some(format!("verdict {verdict}: {}", shorten(&said, 2000))),
        (Some(verdict), None) => Some(format!("verdict {verdict}")),
        (None, said) => said.map(|said| shorten(&said, 2000)),
    }
}

/// The sentences of a text or a list of texts, without blocks of code; `None`
/// when it is data.
fn prose(value: &Value) -> Option<String> {
    let text = match value {
        Value::Array(texts) => texts.iter().map(Value::as_str).collect::<Option<Vec<_>>>()?.join("; "),
        text => text.as_str()?.to_owned(),
    };
    let text: String = text.split("```").step_by(2).collect();
    let text = text.trim();
    let is_data = ["{", "[{", "[[", "[\"", "['"].iter().any(|start| text.starts_with(start));
    (!is_data && !says_nothing(text)).then(|| text.to_owned())
}

/// Something that happened to an attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct JobEvent {
    pub job_id: String,
    pub attempt: u32,
    pub news: News,
}

#[derive(Debug, Clone, PartialEq)]
pub enum News {
    Ended(Box<JobOutcome>),
    /// Its working agent asks and waits.
    Asked(String),
    /// Its working agent used more tokens.
    Used,
    /// Nobody works on it any more, and no result is known.
    Lost,
}

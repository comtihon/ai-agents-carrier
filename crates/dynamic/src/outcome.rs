//! What comes back from an attempt.

use carrier_agents::limits::UsageLimit;
use carrier_core::{Object, Value};
use carrier_expr::{python_str, truthy};
use serde::{Deserialize, Serialize};

use crate::text::shorten;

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
        let value = self.output.as_ref()?.get(field).filter(|v| truthy(v))?;
        Some(python_str(value).trim().to_owned()).filter(|t| !t.is_empty())
    }

    /// A validator's `verdict` turns the work down.
    pub(crate) fn turned_down(&self) -> bool {
        let verdict = self.output.as_ref().and_then(|o| o.get("verdict")).map(python_str).unwrap_or_default();
        matches!(verdict.trim().to_lowercase().as_str(), "fail" | "failed" | "reject" | "rejected" | "no")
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
        // Agents told to return every field write these when they need nothing.
        const NOTHING: [&str; 11] =
            ["", "none", "null", "nil", "n/a", "na", "no", "-", "nothing", "not needed", "false"];
        let request = match self.output.as_ref()?.get("delegate").filter(|v| truthy(v))? {
            Value::Object(fields) => match fields.get("request").filter(|v| truthy(v)) {
                Some(request) => python_str(request),
                None => Value::Object(fields.clone()).to_string(),
            },
            other => python_str(other).trim().to_owned(),
        };
        (!NOTHING.contains(&request.to_lowercase().trim_matches('.'))).then_some(request)
    }

    /// Why a person is needed. Agents often explain it in their output rather
    /// than in the reason they report.
    pub(crate) fn human_reason(&self) -> String {
        let error = self.error.as_deref().unwrap_or_default().trim();
        if !error.is_empty() && !error.ends_with("no reason given") {
            return error.to_owned();
        }
        match self.help_request().or_else(|| self.text("summary")) {
            Some(detail) => format!("the agent needs a person: {}", shorten(&detail, 4000)),
            None if error.is_empty() => "the agent needs a person".into(),
            None => error.to_owned(),
        }
    }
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
    /// Nobody works on it any more, and no result is known.
    Lost,
}

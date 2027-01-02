//! Runs that were started for a session: what is kept of them, and what the
//! backend says about them.

use carrier_core::model::RunStatus;
use carrier_core::Value;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::answer::Answer;
use crate::entry::{EntryKind, NoticeLevel};
use crate::person::Person;
use crate::plan::{ItemAgent, ItemStatus};

/// A run as clients see it in a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkView {
    pub run_id: String,
    pub title: String,
    pub status: RunStatus,
}

/// A run of a session, as it was last seen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRun {
    pub run_id: String,
    pub title: String,
    /// Who asked for it, by id. `None`: the owner of the session.
    #[serde(default)]
    pub by: Option<String>,
    pub status: RunStatus,
    /// When it was noted here, which is before it starts.
    pub at: DateTime<Utc>,
    /// The [`RunReport::mark`] of the last report.
    #[serde(default)]
    pub mark: String,
    /// It ended, and its end is told or about to be. Nobody looks at it again.
    #[serde(default)]
    pub is_over: bool,
    /// The assistant stopped it itself, and is not told of its end.
    #[serde(default)]
    pub is_stopped: bool,
    /// What it asks, or asked when it was last seen.
    #[serde(default)]
    pub asks: Vec<RunAsk>,
}

impl SessionRun {
    pub(crate) fn view(&self) -> WorkView {
        WorkView { run_id: self.run_id.clone(), title: self.title.clone(), status: self.status }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunAsk {
    /// Where the question is in the transcript.
    pub entry: String,
    /// How the run names it.
    pub request: String,
    /// The backend's own note, to find what became of it.
    #[serde(default)]
    pub about: Value,
}

/// What became of a run since it was last seen. Its texts are masked.
#[derive(Debug, Clone)]
pub struct RunReport {
    /// Another one after every change.
    pub mark: String,
    pub status: RunStatus,
    pub jobs: Vec<RunJob>,
    /// What came of it, or why nothing did.
    pub result: Option<String>,
    /// All it asks now.
    pub asks: Vec<NewAsk>,
    /// Answers to what it asked before that were given elsewhere.
    pub answers: Vec<GivenAnswer>,
    /// Set once it ended: what people are told at once. The assistant gets to
    /// know the rest, see [`crate::Message::run`].
    pub end: Option<(NoticeLevel, String)>,
}

#[derive(Debug, Clone)]
pub struct RunJob {
    pub id: String,
    pub title: String,
    pub agent: ItemAgent,
    pub status: ItemStatus,
    /// Or why it was cancelled.
    pub result: Option<String>,
    pub question: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewAsk {
    /// Letters, digits, '-' and '_', 24 at most.
    pub request: String,
    pub about: Value,
    /// A permission or a question.
    pub kind: EntryKind,
}

#[derive(Debug, Clone)]
pub struct GivenAnswer {
    pub entry: String,
    pub answer: Answer,
    pub by: Person,
}

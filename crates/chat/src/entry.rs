use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::person::Person;

/// One thing in the transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    /// 1, 2, 3… in the session, without gaps.
    pub pos: u64,
    pub at: DateTime<Utc>,
    /// Counts up with every change.
    pub rev: u64,
    /// The plan item that was in progress.
    pub plan_item: Option<String>,
    /// Set when the text, or the output of a tool, is too long to be part of
    /// the entry, which then has only its beginning.
    pub blob: Option<Blob>,
    #[serde(flatten)]
    pub kind: EntryKind,
}

/// Where the whole of a long text is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blob {
    pub key: String,
    /// In bytes.
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntryKind {
    User {
        text: String,
        #[serde(default)]
        attachments: Vec<Attachment>,
        delivery: Delivery,
        /// `None` without authentication, and before sessions could be shared:
        /// then it was the owner.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        author: Option<Person>,
    },
    Agent {
        text: String,
        /// Still being written.
        is_open: bool,
    },
    Thought {
        text: String,
        is_open: bool,
    },
    Tool(ToolCall),
    Permission {
        title: String,
        options: Vec<PermissionOption>,
        /// The id of the option chosen.
        answer: Option<String>,
        answered_by: Option<Person>,
    },
    Question {
        questions: Vec<Question>,
        /// One for each question, in their order. Empty: the question was
        /// called off.
        answers: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answered_by: Option<Person>,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
}

impl EntryKind {
    /// What the person is asked, while that is open.
    pub(crate) fn open_question(&self) -> Option<String> {
        match self {
            Self::Permission { title, answer: None, .. } => Some(title.clone()),
            Self::Question { questions, answers: None, .. } => {
                Some(questions.iter().map(|q| q.question.as_str()).collect::<Vec<_>>().join("\n"))
            }
            _ => None,
        }
    }

    /// Say who wrote or answered it where only `owner` can have been.
    pub(crate) fn name_people(&mut self, owner: &Person) {
        match self {
            Self::User { author: author @ None, .. } => *author = Some(owner.clone()),
            // Nobody answers what was called off.
            Self::Question { answers: Some(answers), answered_by: by @ None, .. } if !answers.is_empty() => {
                *by = Some(owner.clone());
            }
            // Once it was no more than the id.
            Self::Permission { answered_by: Some(by), .. } if by.id == owner.id && by.name == by.id => {
                *by = owner.clone();
            }
            _ => {}
        }
    }

    /// The one text that may grow long.
    pub(crate) fn text(&self) -> Option<&String> {
        match self {
            Self::User { text, .. }
            | Self::Agent { text, .. }
            | Self::Thought { text, .. }
            | Self::Notice { text, .. } => Some(text),
            Self::Tool(call) => Some(&call.output),
            Self::Permission { .. } | Self::Question { .. } => None,
        }
    }

    pub(crate) fn text_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::User { text, .. }
            | Self::Agent { text, .. }
            | Self::Thought { text, .. }
            | Self::Notice { text, .. } => Some(text),
            Self::Tool(call) => Some(&mut call.output),
            Self::Permission { .. } | Self::Question { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub name: String,
    pub content_type: String,
    pub blob: Blob,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Queued,
    Sent,
    Failed,
    /// For the other people only: no agent gets it, now or later.
    Note,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub title: String,
    pub tool_kind: ToolKind,
    pub status: ToolStatus,
    pub input: String,
    pub output: String,
    /// Paths of the files it changed.
    #[serde(default)]
    pub diff_files: Vec<String>,
}

/// The kinds of the Agent Client Protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    /// Also any kind a newer agent may invent.
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOption {
    pub id: String,
    pub name: String,
    /// `allow_once`, `allow_always`, `reject_once` or `reject_always`.
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub question: String,
    /// Suggested answers; another text is an answer as well.
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

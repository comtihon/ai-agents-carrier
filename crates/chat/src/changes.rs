use carrier_core::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::entry::{EntryKind, ToolCall, ToolKind, ToolStatus};

/// What one numbered frame of the agent does to the transcript.
///
/// It must follow from the frame alone: a replayed frame has to give the same
/// `inserts` in the same order, because their ids are made of the frame's
/// number and their place in it.
#[derive(Debug, Clone, Default)]
pub struct Frame {
    pub number: u64,
    /// By entry id. Only entries of earlier calls have one the caller knows.
    pub updates: Vec<(String, Change)>,
    pub inserts: Vec<EntryKind>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// More text, or more output of a tool.
    Append(String),
    /// The text is complete.
    Finish,
    Tool(ToolUpdate),
}

/// Fields that are `None` stay as they are.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolUpdate {
    pub title: Option<String>,
    pub tool_kind: Option<ToolKind>,
    pub status: Option<ToolStatus>,
    pub input: Option<String>,
    pub output: Option<String>,
    pub diff_files: Option<Vec<String>>,
}

impl Change {
    pub(crate) fn apply(&self, kind: &mut EntryKind) -> Result<()> {
        match (self, kind) {
            (Self::Append(more), kind) => match kind.text_mut() {
                Some(text) => text.push_str(more),
                None => return Err(mismatch("text")),
            },
            (Self::Finish, EntryKind::Agent { is_open, .. } | EntryKind::Thought { is_open, .. }) => *is_open = false,
            (Self::Finish, _) => return Err(mismatch("an end of its text")),
            (Self::Tool(update), EntryKind::Tool(call)) => update.apply(call),
            (Self::Tool(_), _) => return Err(mismatch("an update of a tool call")),
        }
        Ok(())
    }
}

fn mismatch(what: &str) -> Error {
    Error::Invalid(format!("this kind of transcript entry cannot take {what}"))
}

impl ToolUpdate {
    fn apply(&self, call: &mut ToolCall) {
        fn set<T: Clone>(field: &mut T, new: &Option<T>) {
            if let Some(new) = new {
                field.clone_from(new);
            }
        }
        set(&mut call.title, &self.title);
        set(&mut call.tool_kind, &self.tool_kind);
        set(&mut call.status, &self.status);
        set(&mut call.input, &self.input);
        set(&mut call.output, &self.output);
        set(&mut call.diff_files, &self.diff_files);
    }
}

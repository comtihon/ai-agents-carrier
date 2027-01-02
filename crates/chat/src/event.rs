use std::fmt;
use std::str::FromStr;

use carrier_core::{Error, Value};
use serde::{Deserialize, Serialize};

use crate::entry::Entry;
use crate::plan::Plan;
use crate::session::SessionView;

/// A live change. It carries a state, not a step, so getting one twice does no
/// harm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum Event {
    /// Insert, or replace when `rev` is higher.
    Entry(Entry),
    Append(Append),
    Session(Box<SessionView>),
    Plan(Plan),
    /// What became of the draft of a workflow, as [`crate::Update::Draft`] has it.
    Draft(DraftNews),
    /// The cursor is unknown or too old: load the session again.
    Reset,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DraftNews {
    pub data: Value,
    /// Whose draft it is, by id. Nobody else hears of it.
    #[serde(skip)]
    pub by: Option<String>,
}

/// More text of an entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Append {
    /// Its id.
    pub entry: String,
    /// Of the entry with this text. It fits only an entry with the `rev` before:
    /// one whose text was replaced meanwhile may have the right length as well.
    pub rev: u64,
    /// Where `text` belongs, in UTF-16 code units: that is what `length` of a
    /// JavaScript string counts.
    pub offset: u64,
    pub text: String,
}

/// The event for a changed entry: only what is new when text was added at the
/// end. An entry with a blob shows just the beginning of its text, so there is
/// nothing to append to.
pub(crate) fn entry_changed(before: &Entry, after: Entry) -> Event {
    if let (None, Some(old), Some(new)) = (&after.blob, before.kind.text(), after.kind.text()) {
        let grown = new.strip_prefix(old.as_str()).filter(|more| !more.is_empty());
        let mut same = before.kind.clone();
        if let (Some(more), Some(text)) = (grown, same.text_mut()) {
            text.push_str(more);
            if before.blob.is_none() && same == after.kind {
                let offset = old.encode_utf16().count() as u64;
                return Event::Append(Append {
                    entry: after.id.clone(),
                    rev: after.rev,
                    offset,
                    text: more.to_owned(),
                });
            }
        }
    }
    Event::Entry(after)
}

/// A place in the live changes of a session, `<epoch>.<seq>` on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct Cursor {
    /// Another one whenever the log starts anew, as with another process.
    pub epoch: String,
    pub seq: u64,
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.epoch, self.seq)
    }
}

impl FromStr for Cursor {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        let parsed = text.rsplit_once('.').and_then(|(epoch, seq)| Some((epoch, seq.parse().ok()?)));
        let (epoch, seq) = parsed.ok_or_else(|| Error::BadRequest(format!("'{text}' is no cursor (<epoch>.<seq>)")))?;
        Ok(Self { epoch: epoch.to_owned(), seq })
    }
}

impl From<Cursor> for String {
    fn from(cursor: Cursor) -> Self {
        cursor.to_string()
    }
}

impl TryFrom<String> for Cursor {
    type Error = Error;

    fn try_from(text: String) -> Result<Self, Error> {
        text.parse()
    }
}

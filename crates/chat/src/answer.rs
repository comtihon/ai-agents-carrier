use carrier_core::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::entry::EntryKind;

/// A person's answer to an entry that asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Answer {
    /// The id of an option of a permission.
    Permission { answer: String },
    /// One for each question.
    Question { answers: Vec<String> },
}

impl Answer {
    /// What is kept of it: `written` changes the texts a person wrote. The id
    /// of an option is none.
    pub(crate) fn map_texts(self, written: impl FnMut(String) -> String) -> Self {
        match self {
            Self::Question { answers } => Self::Question { answers: answers.into_iter().map(written).collect() },
            Self::Permission { .. } => self,
        }
    }

    /// Whether `by` gave this very answer before. Who never heard that it
    /// arrived, as the process died meanwhile, sends it again.
    pub(crate) fn is_given(&self, kind: &EntryKind, by: &str) -> bool {
        match (self, kind) {
            (Self::Permission { answer }, EntryKind::Permission { answer: Some(given), answered_by, .. }) => {
                given == answer && answered_by.as_deref() == Some(by)
            }
            (Self::Question { answers }, EntryKind::Question { answers: Some(given), .. }) => given == answers,
            _ => false,
        }
    }

    /// Refuses an answer that does not fit, or comes second.
    pub(crate) fn fill(&self, kind: &mut EntryKind, by: &str) -> Result<()> {
        match (self, kind) {
            (
                Self::Permission { answer: chosen },
                EntryKind::Permission { options, answer: answer @ None, answered_by, .. },
            ) => {
                if !options.iter().any(|option| option.id == *chosen) {
                    return Err(Error::Invalid(format!("'{chosen}' is not one of the options")));
                }
                *answer = Some(chosen.clone());
                *answered_by = Some(by.to_owned());
                Ok(())
            }
            (Self::Question { answers: given }, EntryKind::Question { questions, answers: answers @ None }) => {
                if given.len() != questions.len() {
                    let (asked, got) = (questions.len(), given.len());
                    return Err(Error::Invalid(format!("{asked} questions need as many answers, not {got}")));
                }
                *answers = Some(given.clone());
                Ok(())
            }
            (_, EntryKind::Permission { answer: Some(_), .. } | EntryKind::Question { answers: Some(_), .. }) => {
                Err(Error::Conflict("this was answered already".into()))
            }
            _ => Err(Error::Invalid("the answer does not fit this entry".into())),
        }
    }
}

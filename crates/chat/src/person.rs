use carrier_core::model::Caller;
use serde::{Deserialize, Serialize};

/// Nobody in particular, when authentication is off.
const NOBODY: &str = "system";
const NAME_CHARS: usize = 100;

/// Somebody as the others in a session see them, with the name of then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Stored")]
pub struct Person {
    pub id: String,
    pub name: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Person {
        id: String,
        name: String,
    },
    /// Before people had names here.
    Id(String),
}

impl From<Stored> for Person {
    fn from(stored: Stored) -> Self {
        match stored {
            Stored::Person { id, name } => Self { id, name },
            Stored::Id(id) => Self { name: id.clone(), id },
        }
    }
}

impl Person {
    /// `None` without authentication.
    pub fn of(caller: &Caller) -> Option<Self> {
        let subject = caller.subject()?;
        let names = [&subject.name, &subject.email];
        let name = names.into_iter().flatten().map(|name| clean(name)).find(|name| !name.is_empty());
        Some(Self { id: subject.id.clone(), name: name.unwrap_or_else(|| subject.id.clone()) })
    }

    /// Like [`Self::of`], also when nobody is known.
    pub(crate) fn acting(caller: &Caller) -> Self {
        Self::of(caller).unwrap_or_else(|| Self { id: NOBODY.into(), name: NOBODY.into() })
    }
}

/// People choose their name themselves, and it is shown on one line.
fn clean(name: &str) -> String {
    let words = name.split(|c: char| c.is_whitespace() || c.is_control()).filter(|word| !word.is_empty());
    words.collect::<Vec<_>>().join(" ").chars().take(NAME_CHARS).collect()
}

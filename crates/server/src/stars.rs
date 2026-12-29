//! Workflows people marked with a star, each for themselves.

use std::collections::BTreeSet;
use std::sync::Arc;

use carrier_core::model::{Caller, Document};
use carrier_core::ports::Repository;
use carrier_core::{Error, Result};
use serde::{Deserialize, Serialize};

/// Whose stars they are while nobody signs in.
const NOBODY: &str = "_local";
/// More than anybody finds their way in.
const MOST: usize = 500;
const MAX_RACES: usize = 10;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Starred {
    /// The `sub` of the user.
    pub id: String,
    #[serde(default)]
    pub workflows: BTreeSet<String>,
}

impl Document for Starred {
    const COLLECTION: &'static str = "stars";
    const KIND: &'static str = "stars";

    fn id(&self) -> &str {
        &self.id
    }
}

pub struct Stars(Arc<dyn Repository<Starred>>);

fn owner(caller: &Caller) -> Option<&str> {
    match caller {
        Caller::System => Some(NOBODY),
        Caller::ApiKey { .. } => None,
        Caller::User { subject, .. } => Some(&subject.id).filter(|id| !id.is_empty()).map(String::as_str),
    }
}

impl Stars {
    pub fn new(stars: Arc<dyn Repository<Starred>>) -> Self {
        Self(stars)
    }

    /// The workflows `caller` starred; some may be gone by now.
    pub async fn of(&self, caller: &Caller) -> Result<BTreeSet<String>> {
        let Some(owner) = owner(caller) else { return Ok(BTreeSet::new()) };
        Ok(self.0.get(owner).await?.unwrap_or_default().workflows)
    }

    pub async fn set(&self, caller: &Caller, workflow_id: &str, starred: bool) -> Result<()> {
        let owner = owner(caller).ok_or_else(|| Error::Forbidden("Only a signed-in user has stars".into()))?;
        for _ in 0..MAX_RACES {
            let found = self.0.get_versioned(owner).await?;
            let (mut stars, version) = match found {
                Some(found) => (found.item, Some(found.version)),
                None => (Starred { id: owner.to_owned(), ..Starred::default() }, None),
            };
            let changed = if starred {
                stars.workflows.insert(workflow_id.to_owned())
            } else {
                stars.workflows.remove(workflow_id)
            };
            if !changed {
                return Ok(());
            }
            if starred && stars.workflows.len() > MOST {
                return Err(Error::Invalid(format!("At most {MOST} workflows can have a star")));
            }
            let written = match version {
                Some(version) => self.0.replace_version(&stars, &version).await?,
                None => match self.0.insert(&stars).await {
                    Err(Error::Conflict(_)) => false,
                    result => result.map(|()| true)?,
                },
            };
            if written {
                return Ok(());
            }
        }
        Err(Error::Conflict("Your stars are being changed elsewhere; try again".into()))
    }

    /// With the user who had them.
    pub async fn forget(&self, sub: &str) -> Result<()> {
        self.0.delete(sub).await.map(drop)
    }
}

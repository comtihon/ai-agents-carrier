//! Which repository a fork comes from, by GitHub's number.
//!
//! GitHub names another one when the upstream is deleted: some fork of it takes
//! its place. Its commits must not get into the fork before somebody agreed.

use carrier_core::{Error, Result, Value};
use serde::{Deserialize, Deserializer};

use super::Fork;
use crate::github::settings::GitHub;
use crate::shared::json::text;

/// The numbers stay when a repository is renamed or moves.
#[derive(Debug, Clone, Copy)]
pub(super) struct Origin {
    /// Of the fork itself.
    pub fork: u64,
    pub id: u64,
    /// What somebody wrote into the settings.
    pub confirmed: Option<u64>,
}

/// A number, or one as text: forms know nothing else.
pub(super) fn number<'de, D: Deserializer<'de>>(from: D) -> Result<Option<u64>, D::Error> {
    let value = Value::deserialize(from)?;
    let written = text(&value).trim().to_owned();
    if written.is_empty() {
        return Ok(None);
    }
    let wrong = |_| serde::de::Error::custom(format!("upstream_id: '{written}' is not the number of a repository"));
    written.parse().map(Some).map_err(wrong)
}

impl GitHub {
    /// Why nothing may be taken from the fork's upstream: it is not the one
    /// carrier knows. The first one is taken as it is; `keep` writes it down.
    pub(in crate::github) async fn changed_upstream(&self, fork: &Fork, keep: bool) -> Result<Option<String>> {
        let Fork { origin, parent, .. } = fork;
        let key = format!("fork-upstream:{}", origin.fork);
        let now = format!("{} {}", origin.id, parent.as_str());
        let refuse = |before: &str| {
            Ok(Some(format!(
                "GitHub says it comes from {} now, which is another repository than {before}. Nothing of it was \
                 taken. If that is right, set upstream_id: {} for this fork in the settings of the update",
                parent.as_str(),
                origin.id
            )))
        };
        if let Some(confirmed) = origin.confirmed {
            if confirmed != origin.id {
                return refuse(&format!("number {confirmed}, which its settings name"));
            }
            if keep {
                self.claims.remember(&key, &now).await?;
            }
            return Ok(None);
        }
        let known = match self.claims.noted(&key).await? {
            Some(known) => known,
            None if keep => self.claims.remember_first(&key, &now).await?,
            None => return Ok(None),
        };
        let (id, name) = known.split_once(' ').unwrap_or((&known, "the one before"));
        let id: u64 = id.parse().map_err(|_| Error::internal("the upstream of a fork is not readable"))?;
        if id == origin.id {
            return Ok(None);
        }
        refuse(name)
    }
}

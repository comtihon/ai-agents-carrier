use carrier_core::model::Document;
use carrier_core::ports::{Repository, Versioned};
use carrier_core::{Error, Result};
use chrono::{DateTime, SubsecRound, Utc};

/// How often a change is tried again on what somebody else wrote meanwhile.
pub(crate) const MAX_RACES: usize = 50;

/// Change a stored document without losing anybody else's change: `change` runs
/// again on the newer one when someone was faster. The document as it is now,
/// and whether this changed it.
pub(crate) async fn edit<T: Document + PartialEq>(
    repository: &dyn Repository<T>,
    id: &str,
    mut change: impl FnMut(&mut T) -> Result<()> + Send,
) -> Result<(T, bool)> {
    for _ in 0..MAX_RACES {
        let Some(Versioned { item: before, version }) = repository.get_versioned(id).await? else {
            return Err(Error::not_found(T::KIND, id));
        };
        let mut after = before.clone();
        change(&mut after)?;
        if after == before {
            return Ok((after, false));
        }
        if repository.replace_version(&after, &version).await? {
            return Ok((after, true));
        }
    }
    Err(too_many_races(T::KIND, id))
}

pub(crate) fn too_many_races(kind: &str, id: &str) -> Error {
    Error::Conflict(format!("{kind} '{id}' is changed by too many writers, try again"))
}

/// With the precision the database keeps, so that what is sent live equals what
/// is read later.
pub(crate) fn now() -> DateTime<Utc> {
    Utc::now().trunc_subsecs(3)
}

//! What this crate stores. Collections and field names are shared with other
//! carrier versions.

mod pool;
mod quota;
mod runner;
mod runtime;

use carrier_core::model::Document;
use carrier_core::ports::{Repository, Versioned};
use carrier_core::{Error, Result};

pub use pool::{PoolAssignment, PoolMember, RuntimePool};
pub use quota::{QuotaEntry, QuotaLock};
pub use runner::{
    AgentAuth, AgentLimit, EnrollmentStatus, ProxyRef, Runner, RunnerEnrollment, SignedIn, UpdateSettings, UpdateState,
    UpdateStatus,
};
pub use runtime::{AgentSession, AgentTaskRecord, PoolProgress, PvcLease, TaskStatus, TaskWait, WaitKind, WarmPod};

/// Lost races before [`edit`] gives up.
const MAX_RACES: u32 = 50;

/// Change one stored document without losing anybody else's change: `change`
/// runs again on the newer document when someone was faster. It returns
/// whether there is anything to write. `None` when the document is gone.
pub(crate) async fn edit<T: Document>(
    repository: &dyn Repository<T>,
    id: &str,
    mut change: impl FnMut(&mut T) -> bool + Send,
) -> Result<Option<T>> {
    for _ in 0..MAX_RACES {
        let Some(Versioned { mut item, version }) = repository.get_versioned(id).await? else { return Ok(None) };
        if !change(&mut item) || repository.replace_version(&item, &version).await? {
            return Ok(Some(item));
        }
    }
    Err(Error::Conflict(format!("{} '{id}' is changed by too many writers, try again", T::KIND)))
}

/// [`edit`], starting from `new` when there is no such document yet.
pub(crate) async fn edit_or_insert<T: Document>(
    repository: &dyn Repository<T>,
    id: &str,
    new: impl Fn() -> T + Send,
    mut change: impl FnMut(&mut T) -> bool + Send,
) -> Result<T> {
    for _ in 0..MAX_RACES {
        if let Some(item) = edit(repository, id, &mut change).await? {
            return Ok(item);
        }
        let mut item = new();
        change(&mut item);
        match repository.insert(&item).await {
            Ok(()) => return Ok(item),
            Err(Error::Conflict(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Err(Error::Conflict(format!("{} '{id}' is changed by too many writers, try again", T::KIND)))
}

//! Changing a stored definition without undoing anybody else's change.

use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::{Repository, Versioned};
use carrier_core::{Error, Result};

/// Others save a workflow a few times in a row at most.
const ATTEMPTS: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Written {
    Created,
    Replaced,
    /// The change was not wanted any more.
    Nothing,
}

/// Store what `change` makes of workflow `id` as it is now, or of its absence.
/// `change` is asked again whenever somebody else was faster; `None` leaves
/// the workflow alone. [`Error::Conflict`] when it does not hold still.
pub(crate) async fn change_stored(
    workflows: &dyn Repository<WorkflowDefinition>,
    id: &str,
    change: impl Fn(Option<&WorkflowDefinition>) -> Option<WorkflowDefinition> + Send + Sync,
) -> Result<Written> {
    for _ in 0..ATTEMPTS {
        let stored = workflows.get_versioned(id).await?;
        let Some(new) = change(stored.as_ref().map(|s| &s.item)) else { return Ok(Written::Nothing) };
        match stored {
            Some(Versioned { version, .. }) => {
                if workflows.replace_version(&new, &version).await? {
                    return Ok(Written::Replaced);
                }
            }
            None => match workflows.insert(&new).await {
                Ok(()) => return Ok(Written::Created),
                Err(Error::Conflict(_)) => {}
                Err(error) => return Err(error),
            },
        }
    }
    Err(Error::Conflict(format!("workflow '{id}' is being changed by others; try again")))
}

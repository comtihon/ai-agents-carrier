//! Changing agents and workflows, which may come from a definition repository.

use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use carrier_auth::access::{ScopeRequest, Scoped};
use carrier_core::model::{AgentDefinition, Caller, ItemSource, Owned, Visibility, WorkflowDefinition};
use carrier_core::{Error, Result};
use carrier_steps::scripts::ScriptDefinition;
use tracing::Instrument;

use crate::app::ManagedItems;

/// A definition that can come from a repository.
#[async_trait]
pub(crate) trait Synced: Owned {
    fn source(&self) -> Option<&ItemSource>;

    /// Let its repository refuse the change, or take it over. See
    /// [`ManagedItems`].
    async fn saving(
        &mut self,
        managed: &dyn ManagedItems,
        caller: &Caller,
        stored: &Self,
        visibility: Option<Visibility>,
    ) -> Result<bool>;

    /// The same for deleting it.
    async fn deleting(&self, managed: &dyn ManagedItems, caller: &Caller) -> Result<()>;
}

#[async_trait]
impl Synced for AgentDefinition {
    fn source(&self) -> Option<&ItemSource> {
        self.source.as_ref()
    }

    async fn saving(
        &mut self,
        managed: &dyn ManagedItems,
        caller: &Caller,
        stored: &Self,
        visibility: Option<Visibility>,
    ) -> Result<bool> {
        managed.saving_agent(caller, stored, self, visibility).await
    }

    async fn deleting(&self, managed: &dyn ManagedItems, caller: &Caller) -> Result<()> {
        managed.deleting_agent(caller, self).await
    }
}

#[async_trait]
impl Synced for WorkflowDefinition {
    fn source(&self) -> Option<&ItemSource> {
        self.source.as_ref()
    }

    async fn saving(
        &mut self,
        managed: &dyn ManagedItems,
        caller: &Caller,
        stored: &Self,
        visibility: Option<Visibility>,
    ) -> Result<bool> {
        managed.saving_workflow(caller, stored, self, visibility).await
    }

    async fn deleting(&self, managed: &dyn ManagedItems, caller: &Caller) -> Result<()> {
        managed.deleting_workflow(caller, self).await
    }
}

#[async_trait]
impl Synced for ScriptDefinition {
    fn source(&self) -> Option<&ItemSource> {
        self.source.as_ref()
    }

    async fn saving(
        &mut self,
        managed: &dyn ManagedItems,
        caller: &Caller,
        stored: &Self,
        visibility: Option<Visibility>,
    ) -> Result<bool> {
        managed.saving_script(caller, stored, self, visibility).await
    }

    async fn deleting(&self, managed: &dyn ManagedItems, caller: &Caller) -> Result<()> {
        managed.deleting_script(caller, self).await
    }
}

/// Lost races before [`edit`] gives up.
const MAX_RACES: u32 = 50;

/// Run to the end, also when the client goes away: what is pushed has to be
/// stored, too.
async fn to_the_end<R: Send + 'static>(work: impl Future<Output = Result<R>> + Send + 'static) -> Result<R> {
    tokio::spawn(work.in_current_span()).await.map_err(Error::internal)?
}

/// [`Scoped::edit`] for a definition that may come from a repository.
///
/// The change of one that does is checked completely, then pushed, then
/// stored. Until it is pushed it is made again when someone else was faster;
/// afterwards both changes are joined.
pub(crate) async fn edit<T, F, C>(
    managed: &Arc<dyn ManagedItems>,
    definitions: &Scoped<T>,
    caller: &Caller,
    id: &str,
    scope: &ScopeRequest,
    change: F,
) -> Result<T>
where
    T: Synced,
    F: Fn(T) -> C + Send + Sync,
    C: Future<Output = Result<T>> + Send,
{
    for _ in 0..MAX_RACES {
        let read = definitions.read(caller, id).await?;
        if read.item.source().is_none() {
            break;
        }
        let item = change(read.item.clone()).await?;
        let mut checked = definitions.check_change(caller, item, read, scope).await?;
        let (managed, definitions) = (Arc::clone(managed), definitions.clone());
        let (caller, visibility) = (caller.clone(), scope.visibility);
        let saved = to_the_end(async move {
            let (stored, item) = checked.parts();
            if item.saving(&*managed, &caller, stored, visibility).await? {
                return definitions.store_written_back(checked).await.map(Some);
            }
            definitions.store_change(checked).await
        });
        if let Some(saved) = saved.await? {
            return Ok(saved);
        }
    }
    let ordinary = |stored: T| {
        let changed = stored.source().is_none().then(|| change(stored));
        async move {
            match changed {
                Some(changed) => changed.await,
                None => Err(Error::Conflict(format!(
                    "{} '{id}' was just changed by its repository; load it again and repeat your change",
                    T::RESOURCE.title()
                ))),
            }
        }
    };
    definitions.edit(caller, id, scope, ordinary).await
}

/// [`Scoped::delete`] for a definition that may come from a repository, from
/// which it is deleted first.
pub(crate) async fn delete<T: Synced>(
    managed: &Arc<dyn ManagedItems>,
    definitions: &Scoped<T>,
    caller: &Caller,
    id: &str,
) -> Result<()> {
    let stored = definitions.check_delete(caller, id).await?;
    let (managed, definitions, caller) = (Arc::clone(managed), definitions.clone(), caller.clone());
    to_the_end(async move {
        stored.deleting(&*managed, &caller).await?;
        definitions.delete_written_back(&caller, &stored).await
    })
    .await
}

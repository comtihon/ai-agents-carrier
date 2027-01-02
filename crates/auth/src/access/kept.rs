//! Definitions carrier itself keeps for a user.

use carrier_core::model::{Caller, Owned, Ownership, ResourceKind, Visibility};
use carrier_core::ports::Versioned;
use carrier_core::{Error, Result};
use chrono::Utc;

use super::scoped::{same_content, Scoped, MAX_RACES};

impl<T: Owned> Scoped<T> {
    /// Have exactly `item` stored, as `caller`'s own and shared with nobody.
    ///
    /// For an id that [`Owned::check_new_id`] refuses to people, and a
    /// read-only `item`, so that it stays like this. Somebody may have taken
    /// the id before it was reserved, for instance to see what its user does:
    /// theirs is replaced, whoever they are and whatever they granted.
    pub async fn keep_for(&self, caller: &Caller, mut item: T) -> Result<T> {
        let owner = caller.subject();
        *item.ownership_mut() = Ownership {
            visibility: Visibility::Private,
            owner_id: owner.map(|subject| subject.id.clone()),
            owner_name: owner.and_then(|subject| subject.name.clone()),
            ..Ownership::default()
        };
        for _ in 0..MAX_RACES {
            let found = self.stored.get_versioned(item.id()).await?;
            let is_theirs = |stored: &T| stored.ownership().owner_id == item.ownership().owner_id;
            let written = match &found {
                Some(Versioned { item: stored, .. }) if is_kept(stored, &item)? => return Ok(stored.clone()),
                Some(Versioned { item: stored, version }) => {
                    // Another one than before, when it was somebody else's.
                    let before = Some(stored).filter(|stored| is_theirs(stored));
                    if before.is_none() && T::RESOURCE == ResourceKind::Workflow {
                        self.catalog.forget_workflow(item.id()).await?;
                    }
                    item.stamp(before, Utc::now());
                    self.stored.replace_version(&item, version).await?
                }
                None => {
                    item.stamp(None, Utc::now());
                    match self.stored.insert(&item).await {
                        Err(Error::Conflict(_)) => false,
                        inserted => inserted.map(|()| true)?,
                    }
                }
            };
            if written {
                self.changed(caller, &item).await;
                return Ok(item);
            }
        }
        Err(Self::too_many_races(item.id()))
    }
}

fn is_kept<T: Owned>(stored: &T, item: &T) -> Result<bool> {
    let (now, wanted) = (stored.ownership(), item.ownership());
    let is_private = now.visibility == Visibility::Private && now.grants.is_empty();
    Ok(is_private && now.owner_id == wanted.owner_id && same_content(stored, item)?)
}

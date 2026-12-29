//! Changing a definition whose repository is to have the change first.
//!
//! What was pushed cannot be taken back, so the change is made in two steps:
//! [`Scoped::check_change`] runs everything that can refuse it, and only what
//! it returns can be stored.

use carrier_core::model::{Caller, ItemSource, Owned};
use carrier_core::ports::Versioned;
use carrier_core::{Error, Object, Result, Value};
use chrono::Utc;

use super::scoped::{ScopeRequest, Scoped, MAX_RACES};

/// A change that passed every check, with the version it was checked on.
#[derive(Debug)]
pub struct Checked<T> {
    item: T,
    read: Versioned<T>,
    by: Caller,
}

impl<T> Checked<T> {
    /// The definition as it will be stored.
    pub fn item(&self) -> &T {
        &self.item
    }

    /// The definition it replaces.
    pub fn stored(&self) -> &T {
        &self.read.item
    }

    /// Both, for its repository to set where the changed definition comes
    /// from. Any other change goes unchecked.
    pub fn parts(&mut self) -> (&T, &mut T) {
        (&self.read.item, &mut self.item)
    }
}

impl<T: Owned> Scoped<T> {
    /// What the caller may see, to be changed and given to
    /// [`Self::check_change`].
    pub async fn read(&self, caller: &Caller, id: &str) -> Result<Versioned<T>> {
        self.open(caller, id).await
    }

    /// Everything [`Self::update`] checks, without storing anything.
    pub async fn check_change(
        &self,
        caller: &Caller,
        item: T,
        read: Versioned<T>,
        scope: &ScopeRequest,
    ) -> Result<Checked<T>> {
        let item = self.checked(caller, item, &read.item, scope).await?;
        Ok(Checked { item, read, by: caller.clone() })
    }

    /// Store a change nobody else has yet. `None` when the definition was
    /// changed since it was read: begin again with [`Self::read`].
    pub async fn store_change(&self, change: Checked<T>) -> Result<Option<T>> {
        let Checked { item, read, by } = change;
        if !self.stored.replace_version(&item, &read.version).await? {
            return Ok(None);
        }
        self.changed(&by, &item).await;
        Ok(Some(item))
    }

    /// Store a change its repository has already.
    ///
    /// Nothing is refused any more: the next sync would bring the change
    /// anyway. What others changed meanwhile is kept, and so is their value
    /// where they changed the same field; that is an [`Error::Conflict`] which
    /// names the fields, with everything else stored. So is a definition that
    /// follows a newer commit by now, which is left as it is.
    pub async fn store_written_back(&self, change: Checked<T>) -> Result<T> {
        let Checked { item, read, .. } = change;
        let id = item.id().to_owned();
        self.settle(item, read).await.map_err(|error| match error {
            Error::Conflict(_) => error,
            error => {
                let what = format!("{} '{id}'", T::RESOURCE.title());
                tracing::error!(kind = T::RESOURCE.label(), id, %error, "a change is in its repository but not stored");
                Error::Unavailable(format!(
                    "{what} was changed in its repository, but carrier could not store the change; the next sync of \
                     the repository applies it"
                ))
            }
        })
    }

    async fn settle(&self, item: T, read: Versioned<T>) -> Result<T> {
        let (title, id) = (T::RESOURCE.title(), item.id().to_owned());
        if self.stored.replace_version(&item, &read.version).await? {
            return Ok(item);
        }
        for _ in 0..MAX_RACES {
            let Some(now) = self.stored.get_versioned(&id).await? else {
                return Err(Error::Conflict(format!(
                    "{title} '{id}' was deleted by someone else at the same moment; your change is only in its \
                     repository"
                )));
            };
            let Some((mut merged, kept)) = merge(&read.item, &item, &now.item)? else {
                return Err(Error::Conflict(format!(
                    "{title} '{id}' was changed again in its repository, after your change; load it again"
                )));
            };
            merged.stamp(Some(&now.item), Utc::now());
            if !self.stored.replace_version(&merged, &now.version).await? {
                continue;
            }
            if kept.is_empty() {
                return Ok(merged);
            }
            return Err(Error::Conflict(format!(
                "{title} '{id}' was saved, except for {}: someone else changed that at the same moment; load it \
                 again and repeat this part of your change",
                kept.join(", ")
            )));
        }
        Err(Self::too_many_races(&id))
    }

    /// The definition, if the caller may delete it. For what has to happen
    /// before [`Self::delete_written_back`].
    pub async fn check_delete(&self, caller: &Caller, id: &str) -> Result<T> {
        let stored = self.get(caller, id).await?;
        Self::check_deletable(caller, &stored)?;
        Ok(stored)
    }

    /// Delete what [`Self::check_delete`] returned and its repository does not
    /// have any more. Nothing is refused.
    pub async fn delete_written_back(&self, caller: &Caller, item: &T) -> Result<()> {
        self.remove(caller, item.id()).await
    }
}

/// `ours` and `theirs`, both made from `base`: field by field, whoever changed
/// it. Where both did, `theirs`, and the field is named. `None` when `theirs`
/// follows a commit that is newer than the one of `ours`.
fn merge<T: Owned>(base: &T, ours: &T, theirs: &T) -> Result<Option<(T, Vec<String>)>> {
    let [mut base, mut ours, theirs] = [fields(base)?, fields(ours)?, fields(theirs)?];
    let blob = |fields: &Object| -> Result<Option<String>> {
        let source = fields.get("source").cloned().unwrap_or_default();
        let source: Option<ItemSource> = serde_json::from_value(source).map_err(Error::internal)?;
        Ok(source.map(|source| source.blob))
    };
    let current = blob(&theirs)?;
    if current.is_some() && current != blob(&base)? && current != blob(&ours)? {
        return Ok(None);
    }
    // A sync that did not see our commit yet only names another commit. One
    // that did, and a repository that let go of the item, are newer than we.
    if current.is_some() && current != blob(&ours)? {
        base.insert("source".into(), theirs.get("source").cloned().unwrap_or_default());
    } else {
        ours.insert("source".into(), theirs.get("source").cloned().unwrap_or_default());
    }
    let (mut merged, mut kept) = (theirs.clone(), Vec::new());
    for name in ours.keys().chain(base.keys()) {
        let (before, mine, now) = (base.get(name), ours.get(name), theirs.get(name));
        if mine == before || mine == now || TIMES.contains(&name.as_str()) {
            continue;
        }
        if now != before {
            if !kept.contains(name) {
                kept.push(name.clone());
            }
            continue;
        }
        match mine {
            Some(value) => merged.insert(name.clone(), value.clone()),
            None => merged.shift_remove(name),
        };
    }
    Ok(Some((serde_json::from_value(Value::Object(merged)).map_err(Error::internal)?, kept)))
}

/// Set on every save.
const TIMES: [&str; 2] = ["created_at", "updated_at"];

fn fields<T: Owned>(item: &T) -> Result<Object> {
    match serde_json::to_value(item).map_err(Error::internal)? {
        Value::Object(fields) => Ok(fields),
        _ => Err(Error::internal("a definition is not an object")),
    }
}

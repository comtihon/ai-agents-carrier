use super::*;
use crate::access::Rules;

/// The live changes of one session for one reader.
pub struct Watch {
    pub(super) open: Arc<OpenChat>,
    pub(super) cursor: Cursor,
    pub(super) caller: Caller,
    pub(super) rules: Rules,
}

impl Watch {
    /// The next changes, each with the cursor to go on from. Fails when the
    /// session cannot be read any more, by anybody or by this reader: that is
    /// asked before anything is handed out, and now and then while nothing is.
    /// A change made in another process is known here from the stored session.
    pub async fn next(&mut self) -> Result<Vec<(Cursor, Arc<Event>)>> {
        loop {
            tokio::select! {
                changes = self.open.chat.log().after(&self.cursor) => {
                    let (stored, caller) = self.check().await?;
                    let last = changes.last().map(|(last, _)| last.clone());
                    let shown = self.shown(changes, &caller, &stored).await;
                    self.cursor = last.unwrap_or_else(|| self.cursor.clone());
                    if !shown.is_empty() {
                        return Ok(shown);
                    }
                }
                () = tokio::time::sleep(LOOK_EVERY) => {
                    if !self.open.is_followed.load(Ordering::SeqCst) {
                        self.open.chat.look().await?;
                    }
                    self.check().await?;
                }
            }
        }
    }

    /// The session and the reader as they are now.
    async fn check(&self) -> Result<(StoredSession, Caller)> {
        let stored = self.open.chat.stored().await?;
        let caller = self.rules.current(&self.caller).await?;
        self.rules.check_seeing(&caller, &stored)?;
        Ok((stored, caller))
    }

    async fn shown(
        &self,
        changes: Vec<(Cursor, Arc<Event>)>,
        caller: &Caller,
        stored: &StoredSession,
    ) -> Vec<(Cursor, Arc<Event>)> {
        let user = caller.subject().map(|subject| subject.id.as_str());
        let owner = Rules::owner_for(caller, stored);
        let mut shown = Vec::with_capacity(changes.len());
        for (cursor, event) in changes {
            let event = match &*event {
                Event::Draft(draft) if draft.by.as_deref() != user => continue,
                Event::Session(view) => {
                    let view = self.rules.personal((**view).clone(), caller, stored).await;
                    Arc::new(Event::Session(Box::new(view)))
                }
                Event::Entry(entry) => Arc::new(Event::Entry(named(entry.clone(), owner.as_ref()))),
                _ => event,
            };
            shown.push((cursor, event));
        }
        shown
    }
}

/// `entry` with the people it is from, where that was not stored yet.
pub(super) fn named(mut entry: Entry, owner: Option<&Person>) -> Entry {
    if let Some(owner) = owner {
        entry.kind.name_people(owner);
    }
    entry
}

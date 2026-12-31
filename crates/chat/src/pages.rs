//! The transcript, in pages that are read by their id.

use std::sync::Arc;

use carrier_core::model::Document;
use carrier_core::ports::{Repository, Versioned};
use carrier_core::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::changes::Change;
use crate::edit::{now, too_many_races, MAX_RACES};
use crate::entry::{Entry, EntryKind};
use crate::long_text::LongTexts;
use crate::origin::{frame_of, origin_of, pos_of, FrameId, Origin};

pub(crate) const PAGE: usize = 50;
/// The most entries one read returns.
const MAX_READ: usize = 100;
const KIND: &str = "transcript entry";

/// Fifty entries of a session. The id says which, so reading needs neither
/// sorting nor an index, and a session may grow without limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryPage {
    /// `<session>:<page>`, the first being 1.
    id: String,
    entries: Vec<StoredEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredEntry {
    #[serde(flatten)]
    entry: Entry,
    /// The last frame that changed it.
    frame: Option<FrameId>,
}

impl Document for EntryPage {
    const COLLECTION: &'static str = "chat_entries";
    const KIND: &'static str = "transcript page";

    fn id(&self) -> &str {
        &self.id
    }
}

/// The page of a position.
pub(crate) fn page_of(pos: u64) -> u64 {
    pos.saturating_sub(1) / PAGE as u64 + 1
}

impl EntryPage {
    fn is_full(&self) -> bool {
        self.entries.len() >= PAGE
    }

    /// Insert, or replace one with a lower `rev`; otherwise nothing changes.
    fn put(&mut self, new: StoredEntry) {
        match self.entries.iter_mut().find(|stored| stored.entry.id == new.entry.id) {
            Some(stored) if stored.entry.rev < new.entry.rev => *stored = new,
            Some(_) => {}
            None => self.entries.push(new),
        }
    }

    fn into_entries(self) -> impl DoubleEndedIterator<Item = Entry> {
        self.entries.into_iter().map(|stored| stored.entry)
    }
}

/// The last page there is, or the first when there is none yet.
struct Tail {
    number: u64,
    page: Option<Versioned<EntryPage>>,
}

/// The transcript of one session.
pub(crate) struct Transcript {
    pub session: String,
    pub pages: Arc<dyn Repository<EntryPage>>,
    pub texts: LongTexts,
}

/// An entry before and after a change.
pub(crate) struct Changed {
    pub before: Entry,
    pub after: Entry,
}

impl Transcript {
    fn page_id(&self, number: u64) -> String {
        format!("{}:{number}", self.session)
    }

    async fn page(&self, number: u64) -> Result<Option<EntryPage>> {
        self.pages.get(&self.page_id(number)).await
    }

    /// Look from page `hint` on, which may not be the last one any more.
    async fn tail(&self, hint: u64) -> Result<Tail> {
        let mut number = hint.max(1);
        let mut page = self.pages.get_versioned(&self.page_id(number)).await?;
        while page.as_ref().is_some_and(|page| page.item.is_full()) {
            let Some(next) = self.pages.get_versioned(&self.page_id(number + 1)).await? else { break };
            (number, page) = (number + 1, Some(next));
        }
        Ok(Tail { number, page })
    }

    /// The position of the newest entry; 0 when there is none.
    pub async fn last_pos(&self, hint: u64) -> Result<u64> {
        let tail = self.tail(hint).await?;
        Ok(first_pos(tail.number) - 1 + tail.page.map_or(0, |page| page.item.entries.len() as u64))
    }

    /// The newest entries, one page of them: one or two reads.
    pub async fn newest(&self, hint: u64) -> Result<Vec<Entry>> {
        let tail = self.tail(hint).await?;
        let mut entries: Vec<_> = tail.page.into_iter().flat_map(|page| page.item.into_entries()).collect();
        if entries.len() < PAGE && tail.number > 1 {
            let missing = PAGE - entries.len();
            let previous = self.page(tail.number - 1).await?;
            let mut older: Vec<_> = previous.into_iter().flat_map(EntryPage::into_entries).collect();
            older.drain(..older.len().saturating_sub(missing));
            older.append(&mut entries);
            entries = older;
        }
        Ok(entries)
    }

    /// Up to `limit` entries just before `pos`, oldest first.
    pub async fn before(&self, pos: u64, limit: usize) -> Result<Vec<Entry>> {
        let last = pos.saturating_sub(1);
        self.range(last.saturating_sub(clamped(limit)) + 1, last).await
    }

    /// Up to `limit` entries just after `pos`, oldest first.
    pub async fn after(&self, pos: u64, limit: usize) -> Result<Vec<Entry>> {
        self.range(pos.saturating_add(1), pos.saturating_add(clamped(limit))).await
    }

    async fn range(&self, first: u64, last: u64) -> Result<Vec<Entry>> {
        let mut found = Vec::new();
        if first > last {
            return Ok(found);
        }
        for number in page_of(first)..=page_of(last) {
            let Some(page) = self.page(number).await? else { break };
            found.extend(page.into_entries().filter(|entry| (first..=last).contains(&entry.pos)));
        }
        Ok(found)
    }

    pub async fn entry(&self, id: &str) -> Result<Entry> {
        let page = match pos_of(id) {
            Some(pos) => self.page(page_of(pos)).await?,
            None => None,
        };
        let found = page.and_then(|page| page.into_entries().find(|entry| entry.id == id));
        found.ok_or_else(|| Error::not_found(KIND, id))
    }

    /// The whole text of an entry, however long.
    pub async fn whole_text(&self, id: &str) -> Result<String> {
        let mut races = 0;
        loop {
            // A change replaces the blob, so it can be gone although the entry
            // is not.
            match self.texts.whole(&self.entry(id).await?).await {
                Err(Error::NotFound(_)) if races < MAX_RACES => races += 1,
                result => return result,
            }
        }
    }

    /// Add an entry at the end, or return the one `origin` has made already.
    pub async fn insert(
        &self,
        hint: u64,
        origin: Origin<'_>,
        kind: EntryKind,
        plan_item: Option<String>,
    ) -> Result<Entry> {
        let mut entry = Entry { id: String::new(), pos: 0, at: now(), rev: 1, plan_item, blob: None, kind };
        self.texts.shorten(&self.session, &mut entry).await?;
        for _ in 0..MAX_RACES {
            let Tail { number, page } = self.tail(hint).await?;
            if let Some(known) = self.made_by(origin, number, page.as_ref()).await? {
                self.texts.discard(entry.blob).await;
                return Ok(known);
            }
            let (number, mut page, version) = match page {
                Some(Versioned { item, version }) if !item.is_full() => (number, item, Some(version)),
                full => {
                    let number = if full.is_some() { number + 1 } else { number };
                    (number, EntryPage { id: self.page_id(number), entries: Vec::new() }, None)
                }
            };
            entry.pos = first_pos(number) + page.entries.len() as u64;
            entry.id = format!("{}-{origin}", entry.pos);
            let frame = match origin {
                Origin::Frame(frame, _) => Some(frame),
                Origin::Operation(_) => None,
            };
            page.put(StoredEntry { entry: entry.clone(), frame });
            // The page is written as a whole, so a position is never taken
            // twice and never left out.
            let written = match version {
                Some(version) => self.pages.replace_version(&page, &version).await?,
                None => match self.pages.insert(&page).await {
                    Err(Error::Conflict(_)) => false,
                    result => result.map(|()| true)?,
                },
            };
            if written {
                return Ok(entry);
            }
        }
        Err(too_many_races(EntryPage::KIND, &self.session))
    }

    /// The entry `origin` made before, looking backwards from the tail.
    async fn made_by(
        &self,
        origin: Origin<'_>,
        mut number: u64,
        tail: Option<&Versioned<EntryPage>>,
    ) -> Result<Option<Entry>> {
        let last = number;
        let mut page = tail.map(|tail| tail.item.clone());
        while let Some(current) = page {
            for entry in current.into_entries().rev() {
                if origin_of(&entry.id) == origin.to_string() {
                    return Ok(Some(entry));
                }
                // Frames come in order, so an older one ends the search.
                if let (Origin::Frame(frame, n), Some(found)) = (origin, frame_of(&entry.id)) {
                    if found < (frame, n) {
                        return Ok(None);
                    }
                }
            }
            // A repeated operation follows soon after the first try.
            if number == 1 || (matches!(origin, Origin::Operation(_)) && number < last) {
                break;
            }
            number -= 1;
            page = self.page(number).await?;
        }
        Ok(None)
    }

    /// Apply those `changes` of frames that `id` has not seen. `None`: all of
    /// them were applied before, or change nothing.
    pub async fn update(&self, id: &str, changes: &[(FrameId, &Change)]) -> Result<Option<Changed>> {
        self.edit(id, |stored| {
            let seen = stored.frame;
            let new = changes.iter().filter(|(frame, _)| seen.is_none_or(|seen| *frame > seen));
            let kind = stored.entry.kind.clone();
            for (frame, change) in new {
                change.apply(&mut stored.entry.kind)?;
                stored.frame = Some(*frame);
            }
            if stored.entry.kind == kind {
                stored.frame = seen;
            }
            Ok(())
        })
        .await
    }

    /// Change an entry for a person or carrier.
    pub async fn change(
        &self,
        id: &str,
        mut change: impl FnMut(&mut EntryKind) -> Result<()> + Send,
    ) -> Result<Option<Changed>> {
        self.edit(id, |stored| change(&mut stored.entry.kind)).await
    }

    /// `change` sees the whole text and runs again when someone was faster.
    async fn edit(
        &self,
        id: &str,
        mut change: impl FnMut(&mut StoredEntry) -> Result<()> + Send,
    ) -> Result<Option<Changed>> {
        let missing = || Error::not_found(KIND, id);
        let page_id = self.page_id(page_of(pos_of(id).ok_or_else(missing)?));
        for _ in 0..MAX_RACES {
            let Versioned { item: mut page, version } =
                self.pages.get_versioned(&page_id).await?.ok_or_else(missing)?;
            let stored = page.entries.iter().find(|stored| stored.entry.id == id).ok_or_else(missing)?;
            let before = stored.entry.clone();
            let mut whole = stored.clone();
            if before.blob.is_some() {
                let text = match self.texts.whole(&before).await {
                    // Replaced since the page was read.
                    Err(Error::NotFound(_)) => continue,
                    text => text?,
                };
                if let Some(short) = whole.entry.kind.text_mut() {
                    *short = text;
                }
            }
            let mut after = whole.clone();
            change(&mut after)?;
            if after == whole {
                return Ok(None);
            }
            after.entry.rev += 1;
            self.texts.shorten(&self.session, &mut after.entry).await?;
            page.put(after.clone());
            // After an error it is unknown whether the page was written, so
            // both blobs stay.
            if self.pages.replace_version(&page, &version).await? {
                self.texts.discard(before.blob.clone()).await;
                return Ok(Some(Changed { before, after: after.entry }));
            }
            self.texts.discard(after.entry.blob).await;
        }
        Err(too_many_races(KIND, id))
    }
}

fn first_pos(page: u64) -> u64 {
    (page - 1) * PAGE as u64 + 1
}

fn clamped(limit: usize) -> u64 {
    limit.clamp(1, MAX_READ) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_takes_an_entry_only_with_a_higher_rev() {
        let entry = |rev, text: &str| StoredEntry {
            entry: Entry {
                id: "1-f1.1.0".into(),
                pos: 1,
                at: now(),
                rev,
                plan_item: None,
                blob: None,
                kind: EntryKind::Agent { text: text.into(), is_open: true },
            },
            frame: None,
        };
        let mut page = EntryPage { id: "s:1".into(), entries: Vec::new() };
        for (rev, text) in [(1, "a"), (3, "abc"), (2, "ab"), (3, "other")] {
            page.put(entry(rev, text));
        }
        let texts: Vec<_> = page.into_entries().map(|e| (e.rev, e.kind.text().cloned().unwrap())).collect();
        assert_eq!(texts, [(3, "abc".to_owned())]);
    }
}

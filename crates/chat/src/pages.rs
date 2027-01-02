//! The transcript, in pages that are read by their id.

use std::sync::Arc;

use carrier_core::model::Document;
use carrier_core::ports::{Repository, Versioned};
use carrier_core::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::changes::{Change, ToolUpdate};
use crate::edit::{now, too_many_races, MAX_RACES};
use crate::entry::{Entry, EntryKind};
use crate::long_text::{LongText, LongTexts};
use crate::once::REMEMBERED;
use crate::origin::{frame_of, origin_of, pos_of, FrameId, Origin};
use crate::plan::Author;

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
    /// Who sent the operation that made it.
    sender: Option<Author>,
    #[serde(default)]
    long: LongText,
}

impl StoredEntry {
    fn is_from(&self, origin: Origin<'_>) -> bool {
        match origin {
            Origin::Frame(frame, n) => frame_of(&self.entry.id) == Some((frame, n)),
            Origin::Operation(by, op) => {
                self.sender.as_ref() == Some(by) && origin_of(&self.entry.id).strip_prefix('o') == Some(op.as_str())
            }
        }
    }

    /// Changes nothing when it refuses.
    fn apply(&mut self, change: &Change) -> Result<()> {
        if let (Change::Append(more), Some(blob)) = (change, &mut self.entry.blob) {
            blob.size += more.len() as u64;
            self.long.tail.push_str(more);
            return Ok(());
        }
        change.apply(&mut self.entry.kind)?;
        if matches!(change, Change::Tool(ToolUpdate { output: Some(_), .. })) {
            // Another text, which may be short.
            self.entry.blob = None;
            self.long = LongText::default();
        }
        Ok(())
    }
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

    fn into_entries(self) -> impl Iterator<Item = Entry> {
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

/// One change of a frame, and its place among all the frame does.
pub(crate) type Step<'a> = (FrameId, usize, &'a Change);

pub(crate) struct Updated {
    /// `None`: all was applied before, or changes nothing.
    pub changed: Option<Changed>,
    /// The steps the entry cannot take, and why. A replay gives the same ones.
    pub refused: Vec<(FrameId, usize, Error)>,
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
        self.stored(id).await.map(|stored| stored.entry)
    }

    async fn stored(&self, id: &str) -> Result<StoredEntry> {
        let page = match pos_of(id) {
            Some(pos) => self.page(page_of(pos)).await?,
            None => None,
        };
        let found = page.and_then(|page| page.entries.into_iter().find(|stored| stored.entry.id == id));
        found.ok_or_else(|| Error::not_found(KIND, id))
    }

    /// The whole text of an entry, however long.
    pub async fn whole_text(&self, id: &str) -> Result<String> {
        let mut stored = self.stored(id).await?;
        let mut result = self.texts.whole(&stored.entry, &stored.long).await;
        for _ in 0..MAX_RACES {
            if !matches!(result, Err(Error::NotFound(_))) {
                break;
            }
            // Another text replaces the blob, so it can be gone although the
            // entry is not.
            let now = self.stored(id).await?;
            let key = |stored: &StoredEntry| stored.entry.blob.as_ref().map(|blob| blob.key.clone());
            if key(&now) == key(&stored) {
                break;
            }
            stored = now;
            result = self.texts.whole(&stored.entry, &stored.long).await;
        }
        result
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
        let mut long = LongText::default();
        let written_blob = self.texts.shorten(&self.session, &mut entry, &mut long).await?;
        for _ in 0..MAX_RACES {
            let Tail { number, page } = self.tail(hint).await?;
            if let Some(known) = self.made_by(origin, number, page.as_ref()).await? {
                self.texts.discard(written_blob).await;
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
            let (frame, sender) = match origin {
                Origin::Frame(frame, _) => (Some(frame), None),
                Origin::Operation(by, _) => (None, Some(by.clone())),
            };
            page.put(StoredEntry { entry: entry.clone(), frame, sender, long: long.clone() });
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
        let forgotten = now() - REMEMBERED;
        let mut page = tail.map(|tail| tail.item.clone());
        while let Some(current) = page {
            for stored in current.entries.into_iter().rev() {
                if stored.is_from(origin) {
                    return Ok(Some(stored.entry));
                }
                let is_too_old = match origin {
                    // Frames come in order.
                    Origin::Frame(frame, n) => frame_of(&stored.entry.id).is_some_and(|found| found < (frame, n)),
                    // No repeat comes later than that.
                    Origin::Operation(..) => stored.entry.at < forgotten,
                };
                if is_too_old {
                    return Ok(None);
                }
            }
            if number == 1 {
                break;
            }
            number -= 1;
            page = self.page(number).await?;
        }
        Ok(None)
    }

    /// Apply those `steps` of frames that `id` has not seen.
    pub async fn update(&self, id: &str, steps: &[Step<'_>]) -> Result<Updated> {
        let mut is_there = false;
        let mut refused = Vec::new();
        let edited = self.edit(id, |stored| {
            is_there = true;
            refused.clear();
            let before = stored.clone();
            for (frame, n, change) in steps {
                let is_new = before.frame.is_none_or(|seen| *frame > seen);
                let applied = match is_new {
                    true => stored.apply(change),
                    false => change.apply(&mut stored.entry.kind.clone()),
                };
                match applied {
                    Err(error) => refused.push((*frame, *n, error)),
                    Ok(()) if is_new => stored.frame = Some(*frame),
                    Ok(()) => {}
                }
            }
            if stored.entry == before.entry && stored.long == before.long {
                stored.frame = before.frame;
            }
            Ok(())
        });
        let edited = edited.await;
        let changed = match edited {
            Err(error @ Error::NotFound(_)) if !is_there => {
                refused = steps.iter().map(|(frame, n, _)| (*frame, *n, error.clone())).collect();
                None
            }
            changed => changed?,
        };
        Ok(Updated { changed, refused })
    }

    /// Change an entry for a person or carrier, all but its text: `change`
    /// sees only the beginning of a long one.
    pub async fn change(
        &self,
        id: &str,
        mut change: impl FnMut(&mut EntryKind) -> Result<()> + Send,
    ) -> Result<Option<Changed>> {
        self.edit(id, |stored| change(&mut stored.entry.kind)).await
    }

    /// `change` runs again when someone was faster.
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
            let before = page.entries.iter().find(|stored| stored.entry.id == id).ok_or_else(missing)?.clone();
            let mut after = before.clone();
            change(&mut after)?;
            if after == before {
                return Ok(None);
            }
            after.entry.rev += 1;
            let written_blob = self.texts.shorten(&self.session, &mut after.entry, &mut after.long).await?;
            page.put(after.clone());
            let (before, after) = (before.entry, after.entry);
            // After an error it is unknown whether the page was written, so all
            // blobs stay.
            if self.pages.replace_version(&page, &version).await? {
                let key = |entry: &Entry| entry.blob.as_ref().map(|blob| blob.key.clone());
                self.texts.discard(key(&before).filter(|old| key(&after).as_ref() != Some(old))).await;
                return Ok(Some(Changed { before, after }));
            }
            self.texts.discard(written_blob).await;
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
            sender: None,
            long: LongText::default(),
        };
        let mut page = EntryPage { id: "s:1".into(), entries: Vec::new() };
        for (rev, text) in [(1, "a"), (3, "abc"), (2, "ab"), (3, "other")] {
            page.put(entry(rev, text));
        }
        let texts: Vec<_> = page.into_entries().map(|e| (e.rev, e.kind.text().cloned().unwrap())).collect();
        assert_eq!(texts, [(3, "abc".to_owned())]);
    }
}

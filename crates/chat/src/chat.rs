use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};

use carrier_core::ports::{BlobStore, Repository};
use carrier_core::{Error, Result, Value};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::answer::Answer;
use crate::changes::Frame;
use crate::edit::{edit, now};
use crate::entry::{Entry, EntryKind, NoticeLevel};
use crate::event::{entry_changed, Cursor, Event};
use crate::live::LiveLog;
use crate::long_text::LongTexts;
use crate::once::OpId;
use crate::origin::{FrameId, Origin};
use crate::pages::{page_of, EntryPage, Step, Transcript};
use crate::plan::{Author, Occasion, Plan, PlanOp};
use crate::session::{AgentChoice, Connection, Session, SessionState, SessionView, StoredSession, Work};

mod runs;
mod turns;

pub(crate) use turns::TurnEnd;

/// Where chats are stored.
#[derive(Clone)]
pub struct ChatStores {
    pub sessions: Arc<dyn Repository<StoredSession>>,
    pub plans: Arc<dyn Repository<Plan>>,
    pub pages: Arc<dyn Repository<EntryPage>>,
    pub blobs: Arc<dyn BlobStore>,
}

#[derive(Debug, Clone)]
pub struct NewSession {
    /// Whose it is, as [`crate::owner_of`] names them.
    pub owner: String,
    pub title: String,
    pub goal: String,
    pub project: Option<String>,
    pub agent: Option<AgentChoice>,
}

/// What a client needs to show a session and to follow it from there.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub session: SessionView,
    pub plan: Plan,
    /// The newest ones.
    pub entries: Vec<Entry>,
    pub cursor: Cursor,
}

/// One session, in the process that follows its agent.
///
/// Other processes may write to the same session without anything being lost,
/// but their changes are not in this [`LiveLog`].
pub struct Chat {
    id: String,
    stores: ChatStores,
    transcript: Transcript,
    log: LiveLog,
    /// Held while something is stored and published, so that the log has the
    /// changes in the order they were stored in.
    writing: Mutex<()>,
    /// The session as this process last saw it.
    known: std::sync::Mutex<Option<StoredSession>>,
    /// Something may have been stored that the log does not have.
    is_log_behind: AtomicBool,
}

/// See [`Chat::telling`].
struct Telling<'a> {
    chat: &'a Chat,
    is_told: bool,
}

impl Drop for Telling<'_> {
    fn drop(&mut self) {
        if !self.is_told {
            self.chat.is_log_behind.store(true, Ordering::Relaxed);
            self.chat.log.publish(Event::Reset);
        }
    }
}

impl Chat {
    pub async fn create(stores: ChatStores, new: NewSession) -> Result<Self> {
        let id = Uuid::new_v4().simple().to_string();
        // First, so that there is no session without a plan.
        stores.plans.insert(&Plan::new(&id, new.goal)).await?;
        let created_at = now();
        let session = Session {
            id: id.clone(),
            title: new.title,
            project: new.project,
            agent: new.agent,
            state: SessionState::Idle,
            open_entries: Vec::new(),
            drafts: Vec::new(),
            last_seen: Default::default(),
            created_at,
            updated_at: created_at,
            rev: 1,
        };
        let stored = StoredSession {
            session,
            owner: new.owner,
            last_page: 1,
            has_messages: false,
            connection: None,
            work: Work::default(),
            runs: Vec::new(),
            has_work: false,
        };
        stores.sessions.insert(&stored).await?;
        Ok(Self::new(stores, id))
    }

    /// Take up a stored session.
    pub async fn open(stores: ChatStores, id: &str) -> Result<Self> {
        let chat = Self::new(stores, id.to_owned());
        chat.stored().await?;
        Ok(chat)
    }

    fn new(stores: ChatStores, id: String) -> Self {
        let texts = LongTexts { blobs: Arc::clone(&stores.blobs) };
        let transcript = Transcript { session: id.clone(), pages: Arc::clone(&stores.pages), texts };
        Self {
            id,
            stores,
            transcript,
            log: LiveLog::default(),
            writing: Mutex::default(),
            known: Default::default(),
            is_log_behind: AtomicBool::new(false),
        }
    }

    /// Everything that stores a change and publishes it runs in here.
    ///
    /// When `work` fails or is dropped halfway, its write may have landed, and
    /// a repeat finds nothing left to change or publish. So the readers load
    /// the stored state, and do so again after the next success: the write may
    /// have landed after they looked.
    async fn telling<T>(&self, work: impl Future<Output = Result<T>> + Send) -> Result<T> {
        let mut telling = Telling { chat: self, is_told: false };
        let result = work.await;
        // These refuse a change before anything is written.
        let is_refused = matches!(result, Err(Error::Invalid(_) | Error::Conflict(_) | Error::NotFound(_)));
        telling.is_told = result.is_ok() || is_refused;
        if result.is_ok() && self.is_log_behind.swap(false, Ordering::Relaxed) {
            self.log.publish(Event::Reset);
        }
        result
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn log(&self) -> &LiveLog {
        &self.log
    }

    async fn stored(&self) -> Result<StoredSession> {
        let found = self.stores.sessions.get(&self.id).await?;
        found.ok_or_else(|| Error::not_found("chat session", &self.id))
    }

    /// The session as it is now. When another process changed it, the readers
    /// of this log are told to load it again.
    pub(crate) async fn look(&self) -> Result<StoredSession> {
        let _writing = self.writing.lock().await;
        let stored = self.stored().await?;
        self.saw(&stored, &stored);
        Ok(stored)
    }

    fn saw(&self, found: &StoredSession, now: &StoredSession) {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if known.as_ref().is_some_and(|known| known != found) {
            self.log.publish(Event::Reset);
        }
        *known = Some(now.clone());
    }

    pub async fn plan(&self) -> Result<Plan> {
        self.stores.plans.get(&self.id).await?.ok_or_else(|| Error::not_found("chat plan", &self.id))
    }

    pub async fn snapshot(&self) -> Result<Snapshot> {
        // Before anything is read: what changes meanwhile comes twice rather
        // than never.
        let cursor = self.log.cursor();
        let stored = self.stored().await?;
        let plan = self.plan().await?;
        let entries = self.transcript.newest(stored.last_page).await?;
        Ok(Snapshot { session: SessionView::new(stored, &plan), plan, entries, cursor })
    }

    /// Up to `limit` entries (at most 100) before position `pos`, oldest first:
    /// the newest ones when it is behind the end.
    pub async fn entries_before(&self, pos: u64, limit: usize) -> Result<Vec<Entry>> {
        let last = self.transcript.last_pos(self.stored().await?.last_page).await?;
        self.transcript.before(pos.min(last + 1), limit).await
    }

    /// Up to `limit` entries (at most 100) after position `pos`, oldest first.
    pub async fn entries_after(&self, pos: u64, limit: usize) -> Result<Vec<Entry>> {
        self.transcript.after(pos, limit).await
    }

    /// The whole text of an entry, or output of a tool, however long.
    pub async fn whole_text(&self, entry: &str) -> Result<String> {
        self.transcript.whole_text(entry).await
    }

    /// Change what the session says about itself: title, agent, state, seen.
    pub async fn update_session(&self, mut change: impl FnMut(&mut Session) + Send) -> Result<()> {
        let _writing = self.writing.lock().await;
        self.edit_session(|stored| {
            change(&mut stored.session);
            Ok(())
        })
        .await
        .map(drop)
    }

    /// Change the plan with the operations of the tool `update_plan`: all of
    /// them, or none when one is refused.
    pub async fn update_plan(&self, ops: &[PlanOp], by: Author) -> Result<Plan> {
        let _writing = self.writing.lock().await;
        let pos = self.transcript.last_pos(self.stored().await?.last_page).await?;
        let occasion = Occasion { by, at: now(), pos };
        self.edit_plan(|plan| plan.update(ops, &occasion)).await
    }

    /// Add what does not come from the agent: a message of the user, a notice.
    /// The same `op` of the same sender adds it once.
    pub async fn add(&self, by: &Author, op: &OpId, kind: EntryKind) -> Result<Entry> {
        let _writing = self.writing.lock().await;
        let hint = self.stored().await?.last_page;
        let entry = self.insert(hint, Origin::Operation(by, op), kind).await?;
        self.settle(std::slice::from_ref(&entry), None, |_, _| {}).await?;
        Ok(entry)
    }

    /// Say which connection the next frames come over, by the proxy's id for
    /// it. Frames after `last_frame` of the answer are still missing here.
    pub async fn connect(&self, connection: &str) -> Result<Connection> {
        self.connect_at(connection, 0, None).await
    }

    /// Like [`Self::connect`] when the first `received` frames of a new
    /// connection say nothing about the session. `place`: see
    /// [`crate::AgentLink::place`].
    pub(crate) async fn connect_at(
        &self,
        connection: &str,
        received: u64,
        place: Option<&Value>,
    ) -> Result<Connection> {
        let _writing = self.writing.lock().await;
        let stored = self
            .edit_session(|stored| {
                if let Some(place) = place {
                    stored.work.place.clone_from(place);
                    // The one before was ended for it. It may have been closed
                    // while this one started.
                    stored.work.must_end = stored.is_closed();
                }
                let number = match &stored.connection {
                    Some(current) if current.id == connection => return Ok(()),
                    current => current.as_ref().map_or(0, |current| current.number) + 1,
                };
                stored.connection = Some(Connection { id: connection.to_owned(), number, last_frame: received });
                Ok(())
            })
            .await?;
        stored.connection.ok_or_else(|| Error::Internal(format!("chat '{}' has no connection", self.id)))
    }

    /// Store what `frames` change, in one write per entry they touch, and
    /// return the entries they insert. When this returns, they count as
    /// received; after an error, or when the process dies in it, send them
    /// again, alone or with others.
    ///
    /// Frames must follow `last_frame` without a gap: one that changes nothing
    /// is passed as well, empty. A change its entry cannot take would fail
    /// again with every replay, so it is left out, and a notice in the
    /// transcript says so. The notices are not among the entries returned.
    ///
    /// Several documents change, and any two writes can be the last ones:
    ///
    /// 1. The entries. Each carries its own proof of what it has seen, written
    ///    together with the change: an update the number of its frame, an
    ///    insert the frame in its id. A replay skips exactly what is there.
    /// 2. The plan, when the agent asks something. This sets a state and does
    ///    not count, so doing it again changes nothing.
    /// 3. The session, with the number of the last frame, always at the end.
    ///    Until then the proxy sends the frames again, so nothing is lost;
    ///    because of 1 and 2 nothing is there twice.
    pub async fn apply(&self, connection: u32, frames: &[Frame]) -> Result<Vec<Entry>> {
        self.apply_and(connection, frames, |_, _| {}).await
    }

    /// Like [`Self::apply`]; `also` changes the session in the write of step 3.
    /// It gets the entries inserted, and may run several times.
    pub(crate) async fn apply_and(
        &self,
        connection: u32,
        frames: &[Frame],
        also: impl FnMut(&[Entry], &mut StoredSession) + Send,
    ) -> Result<Vec<Entry>> {
        let _writing = self.writing.lock().await;
        let stored = self.stored().await?;
        let current = self.current_connection(&stored, connection)?;
        let mut last = current.last_frame;
        let mut new = Vec::new();
        for frame in frames.iter().filter(|frame| frame.number > current.last_frame) {
            if frame.number > last + 1 {
                let (missing, got) = (last + 1, frame.number);
                return Err(Error::Conflict(format!("frame {got} came without frame {missing}; send them from there")));
            }
            if frame.number == last + 1 {
                new.push(frame);
                last += 1;
            }
        }
        if new.is_empty() {
            return Ok(Vec::new());
        }

        let id_of = |frame: &Frame| FrameId { connection, frame: frame.number };
        let mut updates: Vec<(&str, Vec<Step<'_>>)> = Vec::new();
        for frame in &new {
            for (n, (entry, change)) in frame.updates.iter().enumerate() {
                // The place of its notice: behind the inserts, should it be refused.
                let step = (id_of(frame), frame.inserts.len() + n, change);
                match updates.iter_mut().find(|(id, _)| id == entry) {
                    Some((_, steps)) => steps.push(step),
                    None => updates.push((entry, vec![step])),
                }
            }
        }
        let mut refused = Vec::new();
        for (entry, steps) in updates {
            let update = async {
                let updated = self.transcript.update(entry, &steps).await?;
                if let Some(changed) = updated.changed {
                    self.log.publish(entry_changed(&changed.before, changed.after));
                }
                Ok(updated.refused)
            };
            refused.extend(self.telling(update).await?);
        }
        refused.sort_by_key(|(frame, n, _)| (*frame, *n));
        let mut inserted: Vec<Entry> = Vec::new();
        for frame in &new {
            for (n, kind) in frame.inserts.iter().enumerate() {
                let hint = inserted.last().map_or(stored.last_page, |entry| page_of(entry.pos));
                inserted.push(self.insert(hint, Origin::Frame(id_of(frame), n), kind.clone()).await?);
            }
            for (id, n, error) in refused.iter().filter(|(id, ..)| *id == id_of(frame)) {
                tracing::error!(session = self.id, frame = id.frame, %error, "left out a change of a chat transcript");
                let text = format!("A change the agent made here could not be stored and was left out: {error}");
                let notice = EntryKind::Notice { level: NoticeLevel::Warning, text };
                self.insert(stored.last_page, Origin::Frame(*id, *n), notice).await?;
            }
        }
        self.settle(&inserted, Some((connection, last)), also).await?;
        Ok(inserted)
    }

    fn current_connection<'a>(&self, stored: &'a StoredSession, number: u32) -> Result<&'a Connection> {
        let current = stored.connection.as_ref().filter(|current| current.number == number);
        current.ok_or_else(|| {
            Error::Conflict(format!("connection {number} of chat '{}' was replaced by a newer one", self.id))
        })
    }

    async fn insert(&self, hint: u64, origin: Origin<'_>, kind: EntryKind) -> Result<Entry> {
        self.telling(async {
            // The assistant works beside its runs, not on them.
            let plan = self.plan().await?;
            let plan_item = plan.current().filter(|item| item.run_id.is_none()).map(|item| item.id.clone());
            let entry = self.transcript.insert(hint, origin, kind, plan_item).await?;
            self.log.publish(Event::Entry(entry.clone()));
            Ok(entry)
        })
        .await
    }

    /// Bring plan and session in line with entries that were just stored; steps
    /// 2 and 3 of [`Self::apply`]. An entry that was answered before a replay
    /// is not open any more.
    async fn settle(
        &self,
        inserted: &[Entry],
        received: Option<(u32, u64)>,
        mut also: impl FnMut(&[Entry], &mut StoredSession) + Send,
    ) -> Result<()> {
        let open: Vec<_> = inserted.iter().filter_map(|e| Some((e, e.kind.open_question()?))).collect();
        if let Some((entry, question)) = open.first() {
            let occasion = Occasion { by: Author::Carrier, at: now(), pos: entry.pos };
            self.edit_plan(|plan| {
                plan.ask(question, &occasion);
                Ok(())
            })
            .await?;
        }
        let page = inserted.iter().map(|entry| page_of(entry.pos)).max().unwrap_or_default();
        self.edit_session(|stored| {
            if let Some((connection, frame)) = received {
                self.current_connection(stored, connection)?;
                if let Some(current) = &mut stored.connection {
                    current.last_frame = current.last_frame.max(frame);
                }
            }
            stored.last_page = stored.last_page.max(page);
            for (entry, _) in &open {
                if !stored.session.open_entries.contains(&entry.id) {
                    stored.session.open_entries.push(entry.id.clone());
                }
            }
            also(inserted, stored);
            Ok(())
        })
        .await
        .map(drop)
    }

    /// Answer a permission or a question, once.
    pub async fn answer(&self, entry: &str, answer: &Answer, by: &str) -> Result<Entry> {
        let _writing = self.writing.lock().await;
        let mut asked = self.transcript.entry(entry).await?;
        if answer.is_given(&asked.kind, by) {
            return Ok(asked);
        }
        answer.fill(&mut asked.kind, by)?;
        // The entry comes last. Should the process die before it, the question
        // is still open and can be answered again; the other way round it would
        // be answered, and the session would wait forever.
        let stored = self
            .edit_session(|stored| {
                stored.session.open_entries.retain(|open| open != entry);
                Ok(())
            })
            .await?;
        if stored.session.open_entries.is_empty() {
            let occasion = Occasion { by: Author::Carrier, at: now(), pos: asked.pos };
            self.edit_plan(|plan| {
                plan.answered(&occasion);
                Ok(())
            })
            .await?;
        }
        self.telling(async {
            let changed = self.transcript.change(entry, |kind| answer.fill(kind, by)).await?;
            let answered = changed.map_or(asked, |changed| changed.after);
            self.log.publish(Event::Entry(answered.clone()));
            Ok(answered)
        })
        .await
    }

    async fn edit_plan(&self, change: impl FnMut(&mut Plan) -> Result<()> + Send) -> Result<Plan> {
        self.telling(async {
            let (plan, changed) = edit(&*self.stores.plans, &self.id, change).await?;
            if changed {
                self.log.publish(Event::Plan(plan.clone()));
                // Goal and progress are part of the session as clients see it.
                self.log.publish(Event::Session(SessionView::new(self.stored().await?, &plan)));
            }
            Ok(plan)
        })
        .await
    }

    async fn edit_session(&self, change: impl FnMut(&mut StoredSession) -> Result<()> + Send) -> Result<StoredSession> {
        self.telling(self.edit_session_untold(change)).await
    }

    async fn edit_session_untold(
        &self,
        mut change: impl FnMut(&mut StoredSession) -> Result<()> + Send,
    ) -> Result<StoredSession> {
        let mut visible = false;
        let mut found = None;
        let (stored, _) = edit(&*self.stores.sessions, &self.id, |stored| {
            found = Some(stored.clone());
            let (before, work) = (stored.session.clone(), stored.work_view());
            change(stored)?;
            stored.session.state = match stored.session.state {
                SessionState::Idle | SessionState::Working if !stored.session.open_entries.is_empty() => {
                    SessionState::NeedsYou
                }
                // Only a run asks between two turns.
                SessionState::NeedsYou if stored.session.open_entries.is_empty() => {
                    let is_between = stored.work.turn.is_none() && !stored.runs.is_empty();
                    if is_between {
                        SessionState::Idle
                    } else {
                        SessionState::Working
                    }
                }
                state => state,
            };
            stored.has_work = stored.needs_follower();
            visible = stored.session != before || stored.work_view() != work;
            if visible {
                stored.session.rev = before.rev + 1;
                // Having been read is no news.
                if stored.session.last_seen == before.last_seen {
                    stored.session.updated_at = now();
                }
            }
            Ok(())
        })
        .await?;
        if let Some(found) = &found {
            self.saw(found, &stored);
        }
        if visible {
            self.log.publish(Event::Session(SessionView::new(stored.clone(), &self.plan().await?)));
        }
        Ok(stored)
    }
}

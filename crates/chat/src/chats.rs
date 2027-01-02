use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use carrier_core::model::{Caller, Visibility};
use carrier_core::ports::{KeyValueStore, LeaseStore};
use carrier_core::{json, Error, Object, Result};
use futures::future::try_join_all;
use serde::Deserialize;
use tokio::sync::Notify;
use tokio::task::{Id, JoinSet};
use tokio::time::Instant;
use uuid::Uuid;

use crate::answer::Answer;
use crate::backend::{AgentBackend, AgentOffer};
use crate::chat::{Chat, ChatStores, NewSession, Snapshot};
use crate::entry::Entry;
use crate::event::{Cursor, Event};
use crate::follower::{Follower, LOOK_EVERY};
use crate::lease::{self, Lease};
use crate::once::{OpId, Operations};
use crate::plan::Author;
use crate::session::{AgentChoice, Seen, SessionState, SessionView, StoredSession, EVERYBODY, USER};

/// About how often every process looks for sessions nobody follows.
const TAKE_UP_EVERY: Duration = Duration::from_secs(5);

/// How long a session stays open after its last use. The cursor of a snapshot is
/// of no use once the session is opened anew, so a reader needs time to connect.
const KEEP_OPEN: Duration = Duration::from_secs(120);

const MAX_NAME: usize = 200;
const MAX_GOAL: usize = 2_000;
/// In bytes.
const MAX_MESSAGE: usize = 256 * 1024;
const MAX_ANSWERS: usize = 32 * 1024;

mod runs;

/// Whose sessions `caller` has. A key that several people know owns nothing:
/// whoever has it could read what the others wrote.
pub fn owner_of(caller: &Caller) -> Result<String> {
    match caller {
        Caller::User { subject, .. } => Ok(format!("{USER}{}", subject.id)),
        // Everybody, when authentication is off.
        Caller::System => Ok(EVERYBODY.into()),
        Caller::ApiKey { .. } => Err(Error::Forbidden("a chat session needs a signed-in person".into())),
    }
}

/// The name of `caller` within a session, without the kind of caller.
fn name_of(caller: &Caller) -> String {
    caller.subject().map_or_else(|| "system".into(), |subject| subject.id.clone())
}

/// What a person asks for with a new session.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewChat {
    /// Empty: the beginning of the first message.
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub project: Option<String>,
    /// `None`: the assistant.
    #[serde(default)]
    pub agent: Option<AgentChoice>,
    /// Who may see it. Only the owner, until sessions can be shared.
    #[serde(default)]
    pub visibility: Option<Visibility>,
}

/// Fields that are `None` stay as they are.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SessionChange {
    #[serde(default)]
    pub title: Option<String>,
    /// From the next turn on.
    #[serde(default)]
    pub model: Option<String>,
}

/// Which part of a transcript.
#[derive(Debug, Clone, Copy)]
pub enum Page {
    Before(u64),
    After(u64),
}

/// A session this process has to do with.
pub(crate) struct OpenChat {
    pub chat: Chat,
    /// Tells the follower that the session changed.
    pub nudge: Notify,
    is_followed: AtomicBool,
}

/// Every chat session, for the routes.
pub struct Chats {
    stores: ChatStores,
    operations: Operations,
    leases: Arc<dyn LeaseStore>,
    backend: Arc<dyn AgentBackend>,
    /// This process, as a holder of leases.
    holder: String,
    /// A little different in each process. In step with each other, one that
    /// cannot reach a machine could always be faster than the one that can.
    take_up_every: Duration,
    /// By id, with the time of the last use. Followers and readers share one,
    /// so that they see the same live changes.
    open: Mutex<HashMap<String, (Arc<OpenChat>, Instant)>>,
    /// There may be a session to take up.
    work: Notify,
}

impl Chats {
    pub fn new(
        stores: ChatStores,
        values: Arc<dyn KeyValueStore>,
        leases: Arc<dyn LeaseStore>,
        backend: Arc<dyn AgentBackend>,
    ) -> Self {
        let id = Uuid::new_v4();
        let take_up_every = TAKE_UP_EVERY + Duration::from_millis(8) * (u32::from(id.as_bytes()[0]) + 1);
        let holder = id.simple().to_string();
        let operations = Operations::new(values);
        Self { stores, operations, leases, backend, holder, take_up_every, open: Mutex::default(), work: Notify::new() }
    }

    // ─── what a person does ─────────────────────────────────────────────

    pub async fn agents(&self, caller: &Caller) -> Result<Vec<AgentOffer>> {
        owner_of(caller)?;
        self.backend.agents(caller).await
    }

    /// The caller's sessions: those that need them first, then the latest.
    pub async fn list(&self, caller: &Caller) -> Result<Vec<SessionView>> {
        let mine = Object::from_iter([("owner".to_owned(), owner_of(caller)?.into())]);
        let stored = self.stores.sessions.find(mine).await?;
        let is_shown = |stored: &StoredSession| {
            let agent = stored.session.agent.as_ref();
            // One with the assistant is begun before anybody knows whether
            // something will be written in it.
            let is_begun = agent.is_some() || stored.has_messages;
            is_begun && self.backend.is_on(agent) && self.backend.check_reading(caller, agent).is_ok()
        };
        let views = stored.into_iter().filter(is_shown).map(|stored| async move {
            let plan = self.stores.plans.get(&stored.session.id).await?;
            let plan = plan.ok_or_else(|| Error::not_found("chat plan", &stored.session.id))?;
            Ok::<_, Error>(SessionView::new(stored, &plan))
        });
        let mut views = try_join_all(views).await?;
        views.sort_by_key(|view| {
            let session = &view.session;
            (session.state != SessionState::NeedsYou, std::cmp::Reverse(session.updated_at))
        });
        Ok(views)
    }

    pub async fn create(&self, caller: &Caller, op: &OpId, new: NewChat) -> Result<Snapshot> {
        let owner = owner_of(caller)?;
        within("title", &new.title, MAX_NAME)?;
        within("goal", &new.goal, MAX_GOAL)?;
        within("project", new.project.as_deref().unwrap_or_default(), MAX_NAME)?;
        if new.visibility.is_some_and(|visibility| visibility != Visibility::Private) {
            return Err(Error::Invalid("a chat cannot be shared yet: its visibility is private".into()));
        }
        self.backend.check(caller, new.agent.as_ref()).await?;
        let body = json!(["create", new.title, new.goal, new.project, new.agent]);
        let NewChat { title, goal, project, agent, .. } = new;
        let written = |text: String| self.backend.written(agent.as_ref(), text);
        let (title, goal, project) = (written(title.trim().to_owned()), written(goal), project.map(written));
        let scope = format!("{owner}:new");
        let new = NewSession { owner, title, goal, project, agent };
        let create = async { Ok(Chat::create(self.stores.clone(), new).await?.id().to_owned()) };
        let id: String = self.operations.once(&scope, op, &body, create).await?;
        self.get(caller, &id).await
    }

    pub async fn get(&self, caller: &Caller, id: &str) -> Result<Snapshot> {
        self.of(caller, id).await?.0.chat.snapshot().await
    }

    pub async fn change(&self, caller: &Caller, id: &str, change: SessionChange) -> Result<SessionView> {
        let (open, stored) = self.of(caller, id).await?;
        if let Some(title) = &change.title {
            within("title", title, MAX_NAME)?;
            if title.trim().is_empty() {
                return Err(Error::Invalid("a session needs a title".into()));
            }
        }
        if let Some(model) = &change.model {
            let agent = stored.session.agent.clone();
            let agent = agent.ok_or_else(|| Error::Invalid("the model of the assistant is a setting".into()))?;
            let agent = AgentChoice { model: Some(model.clone()), ..agent };
            self.backend.check(caller, Some(&agent)).await?;
        }
        let title = change.title.map(|title| self.backend.written(stored.session.agent.as_ref(), title));
        open.chat
            .update_session(|session| {
                if let Some(title) = &title {
                    session.title.clone_from(title);
                }
                if let Some(agent) = session.agent.as_mut().filter(|_| change.model.is_some()) {
                    agent.model.clone_from(&change.model);
                }
            })
            .await?;
        let stored = open.chat.look().await?;
        Ok(SessionView::new(stored, &open.chat.plan().await?))
    }

    /// End the session for good; whoever follows it ends the agent. What was
    /// written stays readable.
    pub async fn close(&self, caller: &Caller, id: &str) -> Result<()> {
        let (open, _) = self.of(caller, id).await?;
        open.chat.close().await?;
        self.tell(&open);
        Ok(())
    }

    /// Up to `limit` entries, at most 100, oldest first.
    pub async fn entries(&self, caller: &Caller, id: &str, page: Page, limit: usize) -> Result<Vec<Entry>> {
        let (open, _) = self.of(caller, id).await?;
        match page {
            Page::Before(pos) => open.chat.entries_before(pos, limit).await,
            Page::After(pos) => open.chat.entries_after(pos, limit).await,
        }
    }

    /// The whole of a text that is too long for its entry.
    pub async fn output(&self, caller: &Caller, id: &str, entry: &str) -> Result<String> {
        self.of(caller, id).await?.0.chat.whole_text(entry).await
    }

    /// Write to the agent. `now`: instead of waiting for the end of the turn,
    /// interrupt it.
    pub async fn send(&self, caller: &Caller, id: &str, op: &OpId, text: String, now: bool) -> Result<Entry> {
        let (open, stored) = self.of(caller, id).await?;
        if text.trim().is_empty() {
            return Err(Error::Invalid("the message is empty".into()));
        }
        if text.len() > MAX_MESSAGE {
            return Err(Error::Invalid(format!("the message is longer than {MAX_MESSAGE} bytes")));
        }
        let agent = stored.session.agent.as_ref();
        self.backend.check(caller, agent).await?;
        let (body, by) = (json!(["message", text, now]), Author::User(name_of(caller)));
        let text = self.backend.written(agent, text);
        // Not asked about one that is a repeat.
        let queue = async {
            self.backend.check_message(caller, agent).await?;
            open.chat.queue(&by, op, text, now).await
        };
        let entry = self.operations.once(&self.scope(caller, id)?, op, &body, queue).await?;
        self.tell(&open);
        Ok(entry)
    }

    /// End the turn, if there is one.
    pub async fn interrupt(&self, caller: &Caller, id: &str, op: &OpId) -> Result<()> {
        let (open, _) = self.of(caller, id).await?;
        let body = json!(["interrupt"]);
        self.operations.once(&self.scope(caller, id)?, op, &body, open.chat.interrupt()).await?;
        self.tell(&open);
        Ok(())
    }

    pub async fn answer(&self, caller: &Caller, id: &str, op: &OpId, entry: &str, answer: Answer) -> Result<Entry> {
        let (open, stored) = self.of(caller, id).await?;
        let body = json!(["answer", entry, answer]);
        if body.to_string().len() > MAX_ANSWERS {
            return Err(Error::Invalid(format!("the answer is longer than {MAX_ANSWERS} bytes")));
        }
        // To allow something is as much as to ask for it.
        let agent = stored.session.agent.as_ref();
        self.backend.check(caller, agent).await?;
        let by = name_of(caller);
        // Before it is compared with the stored one, which is like this too.
        let answer = answer.map_texts(|text| self.backend.written(agent, text));
        // A repeat gets its first result, also when the session is closed now.
        let give = async {
            if stored.is_closed() {
                return Err(Error::Conflict("this session is closed".into()));
            }
            match stored.run_that_asked(entry) {
                Some((run, request)) => self.answer_run(caller, &open.chat, run, request, entry, &answer).await,
                None => open.chat.answer(entry, &answer, &by).await,
            }
        };
        let entry = self.operations.once(&self.scope(caller, id)?, op, &body, give).await?;
        self.tell(&open);
        Ok(entry)
    }

    /// How far the caller has read. It never goes back.
    pub async fn seen(&self, caller: &Caller, id: &str, op: &OpId, seen: Seen) -> Result<()> {
        let (open, _) = self.of(caller, id).await?;
        let (body, name) = (json!(["seen", seen]), name_of(caller));
        let mark = open.chat.update_session(|session| {
            let last = session.last_seen.entry(name.clone()).or_insert(seen);
            *last = Seen { pos: last.pos.max(seen.pos), plan_rev: last.plan_rev.max(seen.plan_rev) };
        });
        self.operations.once(&self.scope(caller, id)?, op, &body, mark).await
    }

    /// Follow the live changes after `cursor`.
    pub async fn watch(&self, caller: &Caller, id: &str, cursor: Cursor) -> Result<Watch> {
        Ok(Watch { open: self.of(caller, id).await?.0, cursor })
    }

    fn scope(&self, caller: &Caller, id: &str) -> Result<String> {
        Ok(format!("{}:{id}", owner_of(caller)?))
    }

    /// The caller's session. Another one's is as absent as one that never was.
    async fn of(&self, caller: &Caller, id: &str) -> Result<(Arc<OpenChat>, StoredSession)> {
        let owner = owner_of(caller)?;
        let stored = self.stores.sessions.get(id).await?.filter(|stored| stored.owner == owner);
        let stored = stored.ok_or_else(|| Error::not_found("chat session", id))?;
        self.backend.check_reading(caller, stored.session.agent.as_ref())?;
        Ok((self.open(id).await?, stored))
    }

    async fn open(&self, id: &str) -> Result<Arc<OpenChat>> {
        if let Some(open) = self.known(id) {
            return Ok(open);
        }
        let chat = Chat::open(self.stores.clone(), id).await?;
        // Another request may have been faster.
        if let Some(open) = self.known(id) {
            return Ok(open);
        }
        let new = Arc::new(OpenChat { chat, nudge: Notify::new(), is_followed: AtomicBool::new(false) });
        let mut open = self.lock();
        open.retain(|_, (open, used)| Arc::strong_count(open) > 1 || used.elapsed() < KEEP_OPEN);
        let (open, _) = open.entry(id.to_owned()).or_insert((new, Instant::now()));
        Ok(Arc::clone(open))
    }

    fn known(&self, id: &str) -> Option<Arc<OpenChat>> {
        let mut open = self.lock();
        let (open, used) = open.get_mut(id)?;
        *used = Instant::now();
        Some(Arc::clone(open))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Arc<OpenChat>, Instant)>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tell(&self, open: &OpenChat) {
        if open.is_followed.load(Ordering::SeqCst) {
            open.nudge.notify_one();
        } else {
            self.work.notify_one();
        }
    }

    // ─── following ──────────────────────────────────────────────────────

    /// Follow every session that has work and that no other process follows,
    /// until `stop`. The agents go on working then, for whoever is next.
    pub async fn run(self: Arc<Self>, stop: impl Future<Output = ()> + Send) {
        let mut followers = JoinSet::new();
        let mut followed: HashMap<Id, String> = HashMap::new();
        tokio::pin!(stop);
        loop {
            match self.unfollowed(&followed).await {
                Ok(sessions) => {
                    for id in sessions {
                        let task = followers.spawn(Arc::clone(&self).follow(id.clone()));
                        followed.insert(task.id(), id);
                    }
                }
                Err(error) => tracing::warn!(%error, "could not look for chat sessions with work"),
            }
            let again = tokio::time::sleep(self.take_up_every);
            tokio::pin!(again);
            loop {
                tokio::select! {
                    () = &mut stop => {
                        followers.shutdown().await;
                        return self.let_go(followed.into_values()).await;
                    }
                    () = self.work.notified() => break,
                    () = &mut again => break,
                    Some(ended) = followers.join_next_with_id() => {
                        let task = match ended {
                            Ok((task, ())) => task,
                            Err(error) => {
                                tracing::error!(%error, "a follower of a chat session broke");
                                error.id()
                            }
                        };
                        followed.remove(&task);
                    }
                }
            }
        }
    }

    async fn unfollowed(&self, followed: &HashMap<Id, String>) -> Result<Vec<String>> {
        let with_work = self.stores.sessions.find(Object::from_iter([("has_work".to_owned(), true.into())])).await?;
        let served = with_work.into_iter().filter(|stored| self.backend.is_on(stored.session.agent.as_ref()));
        let ids = served.map(|stored| stored.session.id);
        Ok(ids.filter(|id| !followed.values().any(|known| known == id)).collect())
    }

    async fn follow(self: Arc<Self>, id: String) {
        let lease = match Lease::take(&self.leases, &id, &self.holder).await {
            Ok(Some(lease)) => lease,
            Ok(None) => return,
            Err(error) => return tracing::warn!(session = id, %error, "could not claim a chat session"),
        };
        let open = match self.open(&id).await {
            Ok(open) => open,
            Err(error) => {
                tracing::warn!(session = id, %error, "could not take up a chat session");
                return lease.release().await;
            }
        };
        let _mark = Followed::mark(&open);
        Follower::new(Arc::clone(&open), Arc::clone(&self.backend), lease).run().await;
    }

    /// The next process need not wait until the leases expire.
    async fn let_go(&self, sessions: impl Iterator<Item = String>) {
        for id in sessions {
            if let Err(error) = self.leases.release(&lease::key(&id), &self.holder).await {
                tracing::warn!(session = id, %error, "could not release a chat session; it expires");
            }
        }
    }
}

/// Says that the session is followed here, however the follower ends.
struct Followed<'a>(&'a OpenChat);

impl<'a> Followed<'a> {
    fn mark(open: &'a OpenChat) -> Self {
        open.is_followed.store(true, Ordering::SeqCst);
        Self(open)
    }
}

impl Drop for Followed<'_> {
    fn drop(&mut self) {
        self.0.is_followed.store(false, Ordering::SeqCst);
    }
}

fn within(what: &str, text: &str, max: usize) -> Result<()> {
    if text.chars().count() > max {
        return Err(Error::Invalid(format!("{what} is longer than {max} characters")));
    }
    Ok(())
}

/// The live changes of one session for one reader.
pub struct Watch {
    open: Arc<OpenChat>,
    cursor: Cursor,
}

impl Watch {
    /// The next changes, each with the cursor to go on from. Fails when the
    /// session cannot be read any more.
    pub async fn next(&mut self) -> Result<Vec<(Cursor, Arc<Event>)>> {
        loop {
            tokio::select! {
                changes = self.open.chat.log().after(&self.cursor) => {
                    if let Some((last, _)) = changes.last() {
                        self.cursor = last.clone();
                    }
                    return Ok(changes);
                }
                () = tokio::time::sleep(LOOK_EVERY) => {
                    // Followed elsewhere: what changes there is known here only
                    // from the stored session.
                    if !self.open.is_followed.load(Ordering::SeqCst) {
                        self.open.chat.look().await?;
                    }
                }
            }
        }
    }
}

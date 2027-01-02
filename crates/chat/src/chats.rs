use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use carrier_core::model::{Caller, Permission, Visibility};
use carrier_core::ports::{KeyValueStore, LeaseStore};
use carrier_core::{json, Error, Object, Result};
use futures::future::try_join_all;
use serde::Deserialize;
use tokio::sync::Notify;
use tokio::time::Instant;
use uuid::Uuid;

use crate::access::{Access, Rules};
use crate::answer::Answer;
use crate::audit::audit;
use crate::backend::{AgentBackend, AgentOffer};
use crate::chat::{Chat, ChatStores, NewSession, Snapshot, Writer};
use crate::entry::Entry;
use crate::event::{Cursor, Event};
use crate::follower::LOOK_EVERY;
use crate::once::{OpId, Operations};
use crate::person::Person;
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

const ONLY_THE_ASKED: &str = "The assistant asks the person it works for now, and only they can answer. You can write \
                              a message of your own.";

mod following;
mod runs;
mod sharing;
mod watch;

use runs::Asked;
pub use sharing::Scope;
use watch::named;
pub use watch::Watch;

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
    /// Who may see it. `None`: only the owner.
    #[serde(default)]
    pub visibility: Option<Visibility>,
    /// See [`Access::team_to_share`].
    #[serde(default)]
    pub team_id: Option<String>,
}

/// Fields that are `None` stay as they are.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SessionChange {
    #[serde(default)]
    pub title: Option<String>,
    /// From the next turn on.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub visibility: Option<Visibility>,
    /// Goes with [`Visibility::Team`].
    #[serde(default)]
    pub team_id: Option<String>,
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
    rules: Rules,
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
        access: Arc<dyn Access>,
    ) -> Self {
        let rules = Rules { access, backend };
        let id = Uuid::new_v4();
        let take_up_every = TAKE_UP_EVERY + Duration::from_millis(8) * (u32::from(id.as_bytes()[0]) + 1);
        let holder = id.simple().to_string();
        let operations = Operations::new(values);
        Self { stores, operations, leases, rules, holder, take_up_every, open: Mutex::default(), work: Notify::new() }
    }

    // ─── what a person does ─────────────────────────────────────────────

    pub async fn agents(&self, caller: &Caller) -> Result<Vec<AgentOffer>> {
        owner_of(caller)?;
        self.rules.backend.agents(caller).await
    }

    /// What the caller may see: first what needs somebody, then the latest.
    pub async fn list(&self, caller: &Caller, scope: Scope) -> Result<Vec<SessionView>> {
        // One with the assistant is begun before anybody knows whether
        // something will be written in it.
        let is_begun = |stored: &StoredSession| stored.session.agent.is_some() || stored.has_messages;
        let stored = self.visible(caller, scope).await?;
        let views = stored.into_iter().filter(is_begun).map(|stored| async move {
            let plan = self.stores.plans.get(&stored.session.id).await?;
            let plan = plan.ok_or_else(|| Error::not_found("chat plan", &stored.session.id))?;
            let view = SessionView::new(stored.clone(), &plan);
            Ok::<_, Error>(self.rules.personal(view, caller, &stored).await)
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
        self.rules.backend.check(caller, new.agent.as_ref()).await?;
        let wanted = new.visibility.unwrap_or(Visibility::Private);
        let (visibility, team_id) = self.sharing(caller, wanted, new.team_id.as_deref(), None).await?.into_parts();
        let mut body = vec![json!("create"), json!(new.title), json!(new.goal), json!(new.project), json!(new.agent)];
        if wanted != Visibility::Private {
            body.extend([json!(wanted), json!(new.team_id)]);
        }
        let NewChat { title, goal, project, agent, .. } = new;
        let written = |text: String| self.rules.backend.written(agent.as_ref(), text);
        let (title, goal, project) = (written(title.trim().to_owned()), written(goal), project.map(written));
        let scope = format!("{owner}:new");
        let owner_name = Person::of(caller).map(|person| person.name);
        let sharing = json!({ "to": visibility, "to_team_id": team_id });
        let new = NewSession { owner, owner_name, visibility, team_id, title, goal, project, agent };
        let create = async {
            let id = Chat::create(self.stores.clone(), new).await?.id().to_owned();
            audit(caller, &id, "create", sharing);
            Ok(id)
        };
        let id: String = self.operations.once(&scope, op, &json!(body), create).await?;
        self.get(caller, &id).await
    }

    pub async fn get(&self, caller: &Caller, id: &str) -> Result<Snapshot> {
        let (open, stored) = self.of(caller, id).await?;
        let mut shown = open.chat.snapshot().await?;
        shown.session = self.rules.personal(shown.session, caller, &stored).await;
        let owner = Rules::owner_for(caller, &stored);
        shown.entries = shown.entries.into_iter().map(|entry| named(entry, owner.as_ref())).collect();
        Ok(shown)
    }

    pub async fn change(&self, caller: &Caller, id: &str, change: SessionChange) -> Result<SessionView> {
        let (open, stored) = self.of(caller, id).await?;
        self.rules.check_managing(caller, &stored)?;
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
            self.rules.backend.check(caller, Some(&agent)).await?;
        }
        let sharing = match change.visibility {
            Some(wanted) => {
                let (team, before) = (change.team_id.as_deref(), stored.team_id.as_deref());
                Some(self.sharing(caller, wanted, team, before).await?)
            }
            None => None,
        };
        let title = change.title.map(|title| self.rules.backend.written(stored.session.agent.as_ref(), title));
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
        if let Some(sharing) = sharing {
            self.share(caller, &open.chat, &stored, sharing).await?;
            // The turn of somebody who lost their access ends.
            self.tell(&open);
        }
        let stored = open.chat.look().await?;
        let view = SessionView::new(stored.clone(), &open.chat.plan().await?);
        Ok(self.rules.personal(view, caller, &stored).await)
    }

    /// End the session for good; whoever follows it ends the agent. What was
    /// written stays readable.
    pub async fn close(&self, caller: &Caller, id: &str) -> Result<()> {
        let (open, stored) = self.of(caller, id).await?;
        self.rules.check_managing(caller, &stored)?;
        open.chat.close().await?;
        audit(caller, id, "close", json!({}));
        self.tell(&open);
        Ok(())
    }

    /// Up to `limit` entries, at most 100, oldest first.
    pub async fn entries(&self, caller: &Caller, id: &str, page: Page, limit: usize) -> Result<Vec<Entry>> {
        let (open, stored) = self.of(caller, id).await?;
        let found = match page {
            Page::Before(pos) => open.chat.entries_before(pos, limit).await?,
            Page::After(pos) => open.chat.entries_after(pos, limit).await?,
        };
        let owner = Rules::owner_for(caller, &stored);
        Ok(found.into_iter().map(|entry| named(entry, owner.as_ref())).collect())
    }

    /// The whole of a text that is too long for its entry.
    pub async fn output(&self, caller: &Caller, id: &str, entry: &str) -> Result<String> {
        self.of(caller, id).await?.0.chat.whole_text(entry).await
    }

    /// Write to the agent. `now`: instead of waiting for the end of the turn,
    /// interrupt it.
    pub async fn send(&self, caller: &Caller, id: &str, op: &OpId, text: String, now: bool) -> Result<Entry> {
        let (open, stored) = self.of(caller, id).await?;
        check_message(&text)?;
        let agent = stored.session.agent.as_ref();
        self.rules.check_acting(caller, &stored).await?;
        let (body, by) = (json!(["message", text, now]), Writer(Person::of(caller)));
        let text = self.rules.backend.written(agent, text);
        // Not asked about one that is a repeat.
        let queue = async {
            self.rules.backend.check_message(caller, agent).await?;
            let entry = open.chat.queue(&by, op, text, now).await?;
            audit(caller, id, "message", json!({ "entry": entry.id }));
            Ok(entry)
        };
        let entry = self.operations.once(&self.scope(caller, id)?, op, &body, queue).await?;
        self.tell(&open);
        Ok(entry)
    }

    /// End the turn, if there is one.
    pub async fn interrupt(&self, caller: &Caller, id: &str, op: &OpId) -> Result<()> {
        let (open, stored) = self.of(caller, id).await?;
        // The owner can always stop what goes on in their chat.
        if !self.rules.manages(caller, &stored) {
            self.rules.check_acting(caller, &stored).await?;
        }
        let interrupt = async {
            open.chat.interrupt().await?;
            audit(caller, id, "interrupt", json!({}));
            Ok(())
        };
        self.operations.once(&self.scope(caller, id)?, op, &json!(["interrupt"]), interrupt).await?;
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
        self.rules.check_acting(caller, &stored).await?;
        let by = Person::acting(caller);
        let user = caller.subject().map(|subject| subject.id.as_str());
        // Before it is compared with the stored one, which is like this too.
        let answer = answer.map_texts(|text| self.rules.backend.written(agent, text));
        // A repeat gets its first result, also when the session is closed now.
        let give = async {
            if stored.is_closed() {
                return Err(Error::Conflict("this session is closed".into()));
            }
            let answered = match stored.run_that_asked(entry) {
                Some((run, request)) => {
                    let is_theirs = stored.writer(&run.by) == user;
                    let asked = Asked { run: &run.run_id, request, entry, is_theirs };
                    self.answer_run(caller, &open.chat, asked, &answer).await?
                }
                None => {
                    if stored.asks_somebody_else(entry, user) {
                        open.chat.check_answer(entry, &answer, &by).await?;
                        return Err(Error::Forbidden(ONLY_THE_ASKED.into()));
                    }
                    open.chat.answer(entry, &answer, &by).await?
                }
            };
            audit(caller, id, "answer", json!({ "entry": entry }));
            Ok(named(answered, Rules::owner_for(caller, &stored).as_ref()))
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
        let open = self.of(caller, id).await?.0;
        Ok(Watch { open, cursor, caller: caller.clone(), rules: self.rules.clone() })
    }

    fn scope(&self, caller: &Caller, id: &str) -> Result<String> {
        Ok(format!("{}:{id}", owner_of(caller)?))
    }

    /// A session the caller may see. Another one is as absent as one that never
    /// was. What they may do in it has to be asked for besides.
    async fn of(&self, caller: &Caller, id: &str) -> Result<(Arc<OpenChat>, StoredSession)> {
        owner_of(caller)?;
        let stored = self.stores.sessions.get(id).await?;
        let stored = stored.ok_or_else(|| Error::not_found("chat session", id))?;
        self.rules.check_seeing(caller, &stored)?;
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
}

fn check_message(text: &str) -> Result<()> {
    if text.trim().is_empty() {
        return Err(Error::Invalid("the message is empty".into()));
    }
    if text.len() > MAX_MESSAGE {
        return Err(Error::Invalid(format!("the message is longer than {MAX_MESSAGE} bytes")));
    }
    Ok(())
}

fn within(what: &str, text: &str, max: usize) -> Result<()> {
    if text.chars().count() > max {
        return Err(Error::Invalid(format!("{what} is longer than {max} characters")));
    }
    Ok(())
}

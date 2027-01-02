use std::collections::BTreeMap;

use carrier_core::model::{Document, Ownership, Visibility};
use carrier_core::Value;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::access::{private, Rights};
use crate::person::Person;
use crate::plan::{Plan, PlanSummary};
use crate::run::{SessionRun, WorkView};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    Working,
    /// A question or a permission is open. [`crate::Chat`] sets and ends this,
    /// whatever else is asked for.
    NeedsYou,
    OutOfQuota,
    Failed,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentChoice {
    pub id: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// How far a user has read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    pub pos: u64,
    pub plan_rev: u64,
}

/// What a session says about itself; the rest of [`SessionView`] is the plan's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub project: Option<String>,
    /// `None`: the assistant of the deployment answers.
    #[serde(default)]
    pub agent: Option<AgentChoice>,
    pub state: SessionState,
    /// By user id.
    #[serde(default)]
    pub last_seen: BTreeMap<String, Seen>,
    /// Permissions and questions that wait for an answer of the user.
    #[serde(default)]
    pub open_entries: Vec<String>,
    /// Workflows that were drafted here, by id, the latest last.
    #[serde(default)]
    pub drafts: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub rev: u64,
}

/// A session as clients get it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionView {
    #[serde(flatten)]
    pub session: Session,
    /// It has no `agent`.
    #[serde(default)]
    pub assistant: bool,
    #[serde(default = "private")]
    pub visibility: Visibility,
    /// The team it is shared with.
    #[serde(default)]
    pub team_id: Option<String>,
    /// `None` without authentication.
    #[serde(default)]
    pub owner: Option<Person>,
    /// What the reader may do. Everybody gets their own, so the live changes
    /// have it only on their way out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can: Option<Rights>,
    /// Runs that were started for it, the latest last.
    #[serde(default)]
    pub work: Vec<WorkView>,
    pub goal: String,
    pub plan_summary: PlanSummary,
}

impl SessionView {
    pub(crate) fn new(stored: StoredSession, plan: &Plan) -> Self {
        let (work, owner) = (stored.work_view(), stored.owner_person());
        let mut session = stored.session;
        // The view also changes with the plan, and must then look newer.
        session.rev += plan.rev;
        Self {
            assistant: session.agent.is_none(),
            session,
            visibility: stored.visibility,
            team_id: stored.team_id,
            owner,
            can: None,
            work,
            goal: plan.goal.clone(),
            plan_summary: plan.summary(),
        }
    }
}

const TITLE_CHARS: usize = 80;

/// The beginning of a message, as the title of its session.
pub(crate) fn title_of(message: &str) -> String {
    let line = message.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    match line.char_indices().nth(TITLE_CHARS) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line.to_owned(),
    }
}

/// Where the frames of an agent come from. A proxy numbers them per connection,
/// so a number means nothing without the connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    /// The proxy's name for it.
    pub id: String,
    /// 1 for the first connection of the session, then 2, 3…
    pub number: u32,
    /// Everything up to this frame is stored.
    pub last_frame: u64,
}

/// The owner of sessions when authentication is off.
pub(crate) const EVERYBODY: &str = "system";
/// Before the id of a user who owns a session.
pub(crate) const USER: &str = "user:";

/// The stored document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSession {
    #[serde(flatten)]
    pub session: Session,
    /// Whose it is. For everybody it is not shared with it does not exist.
    pub(crate) owner: String,
    /// Known once it was shared.
    #[serde(default)]
    pub(crate) owner_name: Option<String>,
    #[serde(default = "private")]
    pub(crate) visibility: Visibility,
    #[serde(default)]
    pub(crate) team_id: Option<String>,
    /// Somebody else than the owner wrote to the agent, if only once.
    #[serde(default)]
    pub(crate) has_guests: bool,
    /// Drafts of others than the owner, whose are in the session.
    #[serde(default)]
    pub(crate) guest_drafts: Vec<GuestDraft>,
    /// Where to look for the end of the transcript. It may lag behind after a
    /// crash; the pages themselves are right.
    pub(crate) last_page: u64,
    pub(crate) connection: Option<Connection>,
    #[serde(default)]
    pub(crate) work: Work,
    /// Clients know them as `work`.
    #[serde(default)]
    pub(crate) runs: Vec<SessionRun>,
    /// Somebody wrote something in it. Only set since there are sessions with
    /// the assistant, and only asked of those.
    #[serde(default)]
    pub(crate) has_messages: bool,
    /// Somebody has to follow it. A field of its own to be searched by.
    #[serde(default)]
    pub(crate) has_work: bool,
}

impl StoredSession {
    /// A message can be sent now. One that failed or met a spent quota holds
    /// up those behind it until the person writes again. Between two turns only
    /// a run can need the person, and that does not keep them from writing.
    pub(crate) fn wants_turn(&self) -> bool {
        let is_ready =
            matches!(self.session.state, SessionState::Idle | SessionState::Working | SessionState::NeedsYou);
        self.work.turn.is_none() && !self.work.queue.is_empty() && is_ready
    }

    /// The turn goes on only when the person does something, and so does the
    /// session: nobody has to follow it meanwhile, which may be forever. Not so
    /// with a permission: that holds up an agent at work.
    pub(crate) fn waits_for_person(&self) -> bool {
        let is_open = |ask: &Ask| ask.is_question && self.session.open_entries.contains(&ask.entry);
        self.work.turn.as_ref().is_some_and(|turn| turn.is_sent && turn.interrupted.is_none())
            && !self.work.asks.is_empty()
            && self.work.asks.iter().all(is_open)
            && !self.work.has_message()
            && !self.is_closed()
    }

    /// Whether the one the turn is for wrote something else instead of answering
    /// its questions. What others write waits behind them.
    pub(crate) fn gives_no_answer(&self) -> bool {
        let Some(turn) = &self.work.turn else { return false };
        let mut messages = self.work.queue.iter().filter(|queued| queued.run.is_none());
        messages.any(|queued| self.writer(&queued.by) == self.writer(&turn.by))
    }

    /// Runs to look at. None once it is closed, which is for good: what they ask
    /// and tell has no place any more, and one may wait for a person forever.
    pub(crate) fn has_open_runs(&self) -> bool {
        !self.is_closed() && self.runs.iter().any(|run| !run.is_over)
    }

    /// The run and its name for the question at `entry`.
    pub(crate) fn run_that_asked(&self, entry: &str) -> Option<(&SessionRun, &str)> {
        let asks = self.runs.iter().flat_map(|run| run.asks.iter().map(move |ask| (run, ask)));
        asks.filter(|(_, ask)| ask.entry == entry).map(|(run, ask)| (run, &*ask.request)).next()
    }

    pub(crate) fn work_view(&self) -> Vec<WorkView> {
        self.runs.iter().map(SessionRun::view).collect()
    }

    pub(crate) fn needs_follower(&self) -> bool {
        let is_at_work = self.work.turn.is_some() && !self.waits_for_person();
        is_at_work || self.wants_turn() || self.work.must_end || self.has_open_runs()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.session.state == SessionState::Closed
    }

    /// Where the backend said its agent works; `None` before the first turn
    /// and once the agent of a closed session was ended, when nothing of it is
    /// needed any more.
    pub fn place(&self) -> Option<&Value> {
        Some(&self.work.place).filter(|place| !place.is_null())
    }

    /// The user it belongs to, by id; see [`crate::owner_of`].
    pub(crate) fn user(&self) -> Option<&str> {
        let is_everybodys = self.owner == EVERYBODY;
        (!is_everybodys).then(|| self.owner.strip_prefix(USER).unwrap_or(&self.owner))
    }

    /// Whose rights something has that was stored with the id `by`. What is
    /// from before there were others is the owner's.
    pub(crate) fn writer<'a>(&'a self, by: &'a Option<String>) -> Option<&'a str> {
        by.as_deref().or_else(|| self.user())
    }

    pub(crate) fn owner_person(&self) -> Option<Person> {
        let id = self.user()?;
        Some(Person { id: id.to_owned(), name: self.owner_name.clone().unwrap_or_else(|| id.to_owned()) })
    }

    pub(crate) fn is_shared(&self) -> bool {
        self.visibility != Visibility::Private
    }

    pub(crate) fn ownership(&self) -> Ownership {
        Ownership {
            visibility: self.visibility,
            owner_id: self.user().map(str::to_owned),
            owner_name: self.owner_name.clone(),
            team_id: self.team_id.clone(),
            grants: Vec::new(),
        }
    }

    /// Whether the turn is of somebody other than `user`. The assistant acts
    /// for that one only, so a question it asks is for them.
    pub(crate) fn asks_somebody_else(&self, entry: &str, user: Option<&str>) -> bool {
        let is_asked = self.work.asks.iter().any(|ask| ask.entry == entry && ask.is_question);
        let writer = self.work.turn.as_ref().map(|turn| self.writer(&turn.by));
        is_asked && writer.is_some_and(|writer| writer != user)
    }

    /// Whether a message of somebody other than `writer` waits.
    pub(crate) fn holds_up_others(&self, writer: Option<&str>) -> bool {
        self.work.queue.iter().any(|queued| self.writer(&queued.by) != writer)
    }

    pub(crate) fn drafts_of(&self, user: Option<&str>) -> Vec<String> {
        if user == self.user() {
            return self.session.drafts.clone();
        }
        let theirs = self.guest_drafts.iter().filter(|draft| Some(draft.by.as_str()) == user);
        theirs.map(|draft| draft.workflow.clone()).collect()
    }

    pub(crate) fn add_draft(&mut self, workflow: &str, by: Option<&str>) {
        match by.filter(|_| by != self.user()) {
            None => {
                let drafts = &mut self.session.drafts;
                drafts.retain(|known| known != workflow);
                drafts.push(workflow.to_owned());
            }
            Some(by) => {
                let draft = GuestDraft { by: by.to_owned(), workflow: workflow.to_owned() };
                self.guest_drafts.retain(|known| *known != draft);
                self.guest_drafts.push(draft);
            }
        }
    }

    /// Whether clients see no difference to `before`.
    pub(crate) fn looks_like(&self, before: &Self) -> bool {
        let sharing = |of: &Self| (of.visibility, of.team_id.clone(), of.owner_name.clone());
        self.session == before.session
            && self.guest_drafts == before.guest_drafts
            && sharing(self) == sharing(before)
            && self.work_view() == before.work_view()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GuestDraft {
    pub by: String,
    pub workflow: String,
}

/// What a process that takes the session over has to know. All of it is written
/// together with `connection.last_frame`, so it fits the frames that follow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Work {
    /// Messages the agent has not got, the next one first.
    pub queue: Vec<Queued>,
    pub turn: Option<Turn>,
    /// How many turns there were.
    pub turns: u64,
    pub threads: Threads,
    /// Questions the agent waits with, until it has the answer.
    pub asks: Vec<Ask>,
    /// The backend's own note of how to find the agent again.
    pub place: Value,
    /// The agent at `place` has to be ended, by whoever reaches it. Stored, so
    /// that neither a restart nor a machine that is away leaves it at work.
    pub must_end: bool,
}

impl Work {
    /// A person's message waits. The result of a run may wait as well.
    pub fn has_message(&self) -> bool {
        self.queue.iter().any(|queued| queued.run.is_none())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Queued {
    pub entry: String,
    pub at: DateTime<Utc>,
    /// Not a message: the run with this id ended, which the entry says.
    #[serde(default)]
    pub run: Option<String>,
    /// Who wrote it, or asked for the run, by id; see [`StoredSession::writer`].
    /// The agent works with their rights.
    #[serde(default)]
    pub by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Turn {
    /// The message it answers.
    pub entry: String,
    /// See [`Queued::run`].
    #[serde(default)]
    pub run: Option<String>,
    /// See [`Queued::by`].
    #[serde(default)]
    pub by: Option<String>,
    /// The message is on its way for certain.
    pub is_sent: bool,
    /// When the person asked for its end.
    pub interrupted: Option<DateTime<Utc>>,
}

/// The entries further updates of the agent belong to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Threads {
    pub text: Option<OpenText>,
    pub tools: Vec<OpenTool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OpenText {
    pub entry: String,
    pub is_thought: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OpenTool {
    /// The agent's id of the call.
    pub call: String,
    pub entry: String,
    pub is_running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Ask {
    pub entry: String,
    /// How the backend names the question to the agent.
    pub request: Value,
    /// Not a permission.
    #[serde(default)]
    pub is_question: bool,
}

impl Document for StoredSession {
    const COLLECTION: &'static str = "chat_sessions";
    const KIND: &'static str = "chat session";

    fn id(&self) -> &str {
        &self.session.id
    }
}

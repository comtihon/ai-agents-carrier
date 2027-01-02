use std::collections::BTreeMap;

use carrier_core::model::{Document, Visibility};
use carrier_core::Value;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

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
    /// Runs that were started for it, the latest last.
    #[serde(default)]
    pub work: Vec<WorkView>,
    pub goal: String,
    pub plan_summary: PlanSummary,
}

impl SessionView {
    pub(crate) fn new(stored: StoredSession, plan: &Plan) -> Self {
        let work = stored.work_view();
        let mut session = stored.session;
        // The view also changes with the plan, and must then look newer.
        session.rev += plan.rev;
        Self {
            assistant: session.agent.is_none(),
            session,
            visibility: private(),
            work,
            goal: plan.goal.clone(),
            plan_summary: plan.summary(),
        }
    }
}

/// Until sessions can be shared.
fn private() -> Visibility {
    Visibility::Private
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
    /// Whose it is. For everybody else it does not exist.
    pub(crate) owner: String,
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

    /// Runs to look at. None once it is closed, which is for good: what they ask
    /// and tell has no place any more, and one may wait for a person forever.
    pub(crate) fn has_open_runs(&self) -> bool {
        !self.is_closed() && self.runs.iter().any(|run| !run.is_over)
    }

    /// The run and its name for the question at `entry`.
    pub(crate) fn run_that_asked(&self, entry: &str) -> Option<(&str, &str)> {
        let asks = self.runs.iter().flat_map(|run| run.asks.iter().map(move |ask| (run, ask)));
        asks.filter(|(_, ask)| ask.entry == entry).map(|(run, ask)| (&*run.run_id, &*ask.request)).next()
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Turn {
    /// The message it answers.
    pub entry: String,
    /// See [`Queued::run`].
    #[serde(default)]
    pub run: Option<String>,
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

use std::collections::BTreeMap;

use carrier_core::model::Document;
use carrier_core::Value;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::plan::{Plan, PlanSummary};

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
    pub agent: AgentChoice,
    pub state: SessionState,
    /// By user id.
    #[serde(default)]
    pub last_seen: BTreeMap<String, Seen>,
    /// Permissions and questions that wait for an answer of the user.
    #[serde(default)]
    pub open_entries: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub rev: u64,
}

/// A session as clients get it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionView {
    #[serde(flatten)]
    pub session: Session,
    pub goal: String,
    pub plan_summary: PlanSummary,
}

impl SessionView {
    pub fn new(mut session: Session, plan: &Plan) -> Self {
        // The view also changes with the plan, and must then look newer.
        session.rev += plan.rev;
        Self { session, goal: plan.goal.clone(), plan_summary: plan.summary() }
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
    /// Somebody has to follow it. A field of its own to be searched by.
    #[serde(default)]
    pub(crate) has_work: bool,
}

impl StoredSession {
    /// A message can be sent now. One that failed or met a spent quota holds
    /// up those behind it until the person writes again.
    pub(crate) fn wants_turn(&self) -> bool {
        let is_ready = matches!(self.session.state, SessionState::Idle | SessionState::Working);
        self.work.turn.is_none() && !self.work.queue.is_empty() && is_ready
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Queued {
    pub entry: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Turn {
    /// The message it answers.
    pub entry: String,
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
}

impl Document for StoredSession {
    const COLLECTION: &'static str = "chat_sessions";
    const KIND: &'static str = "chat session";

    fn id(&self) -> &str {
        &self.session.id
    }
}

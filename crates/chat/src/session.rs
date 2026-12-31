use std::collections::BTreeMap;

use carrier_core::model::Document;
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

/// The stored document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSession {
    #[serde(flatten)]
    pub session: Session,
    /// Where to look for the end of the transcript. It may lag behind after a
    /// crash; the pages themselves are right.
    pub(crate) last_page: u64,
    pub(crate) connection: Option<Connection>,
    /// Entries that wait for an answer of a person.
    #[serde(default)]
    pub(crate) waiting: Vec<String>,
}

impl Document for StoredSession {
    const COLLECTION: &'static str = "chat_sessions";
    const KIND: &'static str = "chat session";

    fn id(&self) -> &str {
        &self.session.id
    }
}

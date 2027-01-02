use async_trait::async_trait;
use carrier_core::model::Caller;
use carrier_core::{Error, Result, Value};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::answer::Answer;
use crate::changes::ToolUpdate;
use crate::entry::{NoticeLevel, PermissionOption, Question};
use crate::person::Person;
use crate::run::{RunReport, SessionRun};
use crate::session::{AgentChoice, Connection, Session};

/// Reaches what answers in a session: a coding agent, or the assistant where no
/// agent is named. Everything it hands over has its secrets masked, errors too:
/// they are shown in the transcript.
#[async_trait]
pub trait AgentBackend: Send + Sync {
    /// The agents `caller` may open a session with.
    async fn agents(&self, caller: &Caller) -> Result<Vec<AgentOffer>>;

    /// Whether sessions with `agent` are switched on. Nobody follows the others.
    fn is_on(&self, agent: Option<&AgentChoice>) -> bool {
        let _ = agent;
        true
    }

    /// Refuse a kind of session `caller` may not even read. What became of the
    /// agent since does not matter.
    fn check_reading(&self, caller: &Caller, agent: Option<&AgentChoice>) -> Result<()> {
        let _ = (caller, agent);
        Ok(())
    }

    /// Refuse an agent `caller` may not use, or not in this way. Asked again
    /// with every message and answer: access can be taken away.
    async fn check(&self, caller: &Caller, agent: Option<&AgentChoice>) -> Result<()>;

    /// [`Self::check`] for a user who is not asking now, by their id; `None` is
    /// everybody, without authentication. What cannot be known of them counts
    /// against them.
    async fn check_absent(&self, user: Option<&str>, agent: Option<&AgentChoice>) -> Result<()>;

    /// Refuse a new message of somebody who may use the agent, because they
    /// have to wait for something.
    async fn check_message(&self, caller: &Caller, agent: Option<&AgentChoice>) -> Result<()> {
        let _ = (caller, agent);
        Ok(())
    }

    /// What is stored and sent of a text a person wrote: a message, an answer
    /// to a question, or the title, goal or project of a session.
    fn written(&self, agent: Option<&AgentChoice>, text: String) -> String {
        let _ = agent;
        text
    }

    /// Ask for a place among those who use the agent, for one turn of `user`
    /// (see [`Self::check_absent`]). `since` orders the queue.
    async fn admit(
        &self,
        session: &Session,
        user: Option<&str>,
        since: DateTime<Utc>,
        kind: TurnKind,
    ) -> Result<Admission>;

    /// Start the agent. With the `place` of an earlier link it goes on from
    /// there.
    async fn open(&self, session: &Session, place: Option<&Value>) -> Result<Opened>;

    /// Whether an agent started at `place` still is what it would be if it were
    /// started now. Its definition, and with it what it may do, can change.
    async fn is_current(&self, session: &Session, place: &Value) -> Result<bool>;

    /// Take up a connection another process left, after its `last_frame`, with
    /// the prompt that was sent at `place`: the message `entry`, if it arrived.
    /// `None` when it is gone for good; an error when trying again may help.
    async fn resume(
        &self,
        session: &Session,
        place: &Value,
        connection: &Connection,
        entry: &str,
    ) -> Result<Option<Box<dyn AgentLink>>>;

    /// End the agent of `session` at `place`, and take from it what it was allowed. `None`
    /// once both are done, or need not be; until then the place to call this
    /// with again, here or in a process that reaches the machine.
    async fn end(&self, session: &Session, place: &Value) -> Result<Option<Value>>;

    /// What became of a run of a session since [`SessionRun::mark`]; `None` when
    /// nothing changed. Asked about once a second, so it has to be cheap then.
    async fn look_at_run(&self, run: &SessionRun) -> Result<Option<RunReport>> {
        let _ = run;
        Ok(None)
    }

    /// Give a run the answer of `caller` to its question `request`.
    /// [`Error::Conflict`] when it does not wait for one any more.
    async fn answer_run(&self, caller: &Caller, run_id: &str, request: &str, answer: &Answer) -> Result<()> {
        let _ = (caller, request, answer);
        Err(Error::not_found("run", run_id))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOffer {
    pub id: String,
    pub name: String,
    /// Empty until the agent worked for carrier once.
    pub models: Vec<ModelOffer>,
    pub can_start: bool,
    /// Why it cannot.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOffer {
    pub id: String,
    pub name: String,
}

/// What a place is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnKind {
    /// Somebody wrote a message.
    Message,
    /// Nobody did: a run ended, and the agent has to tell what came of it.
    Result,
    /// The turn is going on already, so it gets a place over the limit.
    Running,
}

pub enum Admission {
    Granted(Box<dyn TurnSlot>),
    /// Others are before it: ask again soon, or the place in the queue is lost.
    Queued,
    /// This process cannot reach the agent now. Another one may.
    Unreachable,
    OutOfQuota(String),
}

/// Held while a turn goes on.
#[async_trait]
pub trait TurnSlot: Send {
    async fn release(self: Box<Self>);
}

pub struct Opened {
    pub link: Box<dyn AgentLink>,
    /// What the person should know about it.
    pub notes: Vec<String>,
}

/// What the agent has to answer: what a person wrote, or that a run ended.
#[derive(Debug, Clone, Copy)]
pub struct Message<'a> {
    /// Its entry in the transcript, which no other message has.
    pub entry: &'a str,
    pub text: &'a str,
    /// For whom the agent works in this turn, by id; see
    /// [`AgentBackend::check_absent`]. They wrote the message, or are told what
    /// came of the run.
    pub user: Option<&'a str>,
    /// Who wrote it, as the others see them. `None`: nobody, or nobody knows.
    pub author: Option<&'a Person>,
    /// Who wrote all that was sent before sessions could be shared.
    pub owner: Option<&'a Person>,
    /// Others than the owner write in this session as well.
    pub has_guests: bool,
    /// Nobody wrote it: the run with this id ended, and the agent has to tell
    /// what came of it.
    pub run: Option<&'a str>,
}

/// A live connection to an agent. Dropping it leaves the agent at work, for a
/// process that takes the session over.
#[async_trait]
pub trait AgentLink: Send {
    /// The proxy's name for the connection, and how many of its frames were
    /// received while it was opened.
    fn connection(&self) -> (String, u64);

    /// What [`AgentBackend::resume`] needs to find the agent and the prompt
    /// that is sent next. Stored before that is sent.
    fn place(&self) -> Value;

    /// Bring the agent in line with the choice, which may have changed since
    /// the last turn.
    async fn configure(&mut self, agent: &AgentChoice) -> Result<()>;

    /// Begin a turn. Returns when the message is on its way. Like the other
    /// calls it must not wait for long for a machine that is away: meanwhile
    /// nobody sees what the person wants.
    async fn prompt(&mut self, message: &Message<'_>) -> Result<()>;

    /// Whether the agent knows a message again, so that one that may have
    /// arrived can be sent a second time.
    fn knows_messages(&self) -> bool {
        false
    }

    /// Ask the agent to end the turn; [`Update::Ended`] follows.
    async fn interrupt(&mut self) -> Result<()>;

    /// Answer the question `request`, or call it off: then nobody will answer.
    /// May be repeated.
    async fn answer(&mut self, request: &Value, answer: Option<&Answer>) -> Result<()>;

    /// What the agent says next; `None` when the connection is gone. Nothing
    /// is lost when the future is dropped.
    async fn next(&mut self) -> Option<Numbered>;

    /// Everything up to `frame` is stored and is not asked for again.
    fn stored(&mut self, frame: u64) {
        let _ = frame;
    }

    /// End the agent.
    async fn close(self: Box<Self>);
}

/// An update with the number of the last frame it is made of. The numbers rise;
/// one that is skipped is a frame that arrived and says nothing. A link that
/// misses a frame ends instead, and a connection taken up again gives the same updates with the same ones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Numbered {
    pub frame: u64,
    pub update: Update,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Update {
    /// The next piece of a message, or of what the agent thinks.
    Text {
        text: String,
        is_thought: bool,
    },
    /// The start of a tool call, or a change of one. `call`: the agent's id.
    Tool {
        call: String,
        change: ToolUpdate,
    },
    /// The agent wants to be allowed something its policy does not settle.
    Ask {
        request: Value,
        title: String,
        options: Vec<PermissionOption>,
    },
    /// The agent cannot go on without an answer. It does nothing meanwhile, and
    /// whoever takes the session over later can pass the answer on.
    Question {
        request: Value,
        questions: Vec<Question>,
    },
    /// The draft of a workflow changed. `data` is for the clients.
    Draft {
        workflow_id: String,
        data: Value,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
    Ended(End),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum End {
    Done,
    /// It was interrupted.
    Cancelled,
    OutOfQuota(String),
    Failed(String),
}

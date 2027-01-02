use async_trait::async_trait;
use carrier_chat::{
    Admission, AgentBackend, AgentChoice, AgentLink, AgentOffer, Answer, Connection, Opened, RunReport, Session,
    SessionRun, TurnKind,
};
use carrier_core::model::{Caller, Permission};
use carrier_core::{Error, Result, Value};
use chrono::{DateTime, Utc};

use super::backend::MachineAgents;
use crate::plugins::chat::assistant::Assistant;

/// Whoever answers in a session: the assistant, unless it names an agent.
pub struct Answerers {
    pub assistant: Assistant,
    /// `None` while sessions on machines are switched off.
    pub machines: Option<MachineAgents>,
}

impl Answerers {
    fn of(&self, agent: Option<&AgentChoice>) -> Result<&dyn AgentBackend> {
        let off = || Error::Unavailable("chat sessions on machines are switched off (CHAT_SESSIONS_ENABLED)".into());
        match (agent, &self.machines) {
            (None, _) => Ok(&self.assistant),
            (Some(_), Some(machines)) => Ok(machines),
            (Some(_), None) => Err(off()),
        }
    }

    fn for_session(&self, session: &Session) -> Result<&dyn AgentBackend> {
        self.of(session.agent.as_ref())
    }
}

#[async_trait]
impl AgentBackend for Answerers {
    /// None for somebody who may not work with them.
    async fn agents(&self, caller: &Caller) -> Result<Vec<AgentOffer>> {
        match &self.machines {
            Some(machines) if caller.has(Permission::ChatSessions) => machines.agents(caller).await,
            _ => Ok(Vec::new()),
        }
    }

    fn is_on(&self, agent: Option<&AgentChoice>) -> bool {
        self.of(agent).is_ok()
    }

    fn check_reading(&self, caller: &Caller, agent: Option<&AgentChoice>) -> Result<()> {
        self.of(agent)?.check_reading(caller, agent)
    }

    async fn check(&self, caller: &Caller, agent: Option<&AgentChoice>) -> Result<()> {
        self.of(agent)?.check(caller, agent).await
    }

    async fn check_message(&self, caller: &Caller, agent: Option<&AgentChoice>) -> Result<()> {
        self.of(agent)?.check_message(caller, agent).await
    }

    async fn check_absent(&self, user: Option<&str>, agent: Option<&AgentChoice>) -> Result<()> {
        self.of(agent)?.check_absent(user, agent).await
    }

    fn written(&self, agent: Option<&AgentChoice>, text: String) -> String {
        match self.of(agent) {
            Ok(backend) => backend.written(agent, text),
            Err(_) => text,
        }
    }

    async fn admit(
        &self,
        session: &Session,
        user: Option<&str>,
        since: DateTime<Utc>,
        kind: TurnKind,
    ) -> Result<Admission> {
        self.for_session(session)?.admit(session, user, since, kind).await
    }

    async fn open(&self, session: &Session, place: Option<&Value>) -> Result<Opened> {
        self.for_session(session)?.open(session, place).await
    }

    async fn is_current(&self, session: &Session, place: &Value) -> Result<bool> {
        self.for_session(session)?.is_current(session, place).await
    }

    async fn resume(
        &self,
        session: &Session,
        place: &Value,
        connection: &Connection,
        entry: &str,
    ) -> Result<Option<Box<dyn AgentLink>>> {
        self.for_session(session)?.resume(session, place, connection, entry).await
    }

    async fn end(&self, session: &Session, place: &Value) -> Result<Option<Value>> {
        self.for_session(session)?.end(session, place).await
    }

    /// Only the assistant starts runs.
    async fn look_at_run(&self, run: &SessionRun) -> Result<Option<RunReport>> {
        self.assistant.look_at_run(run).await
    }

    async fn answer_run(&self, caller: &Caller, run_id: &str, request: &str, answer: &Answer) -> Result<()> {
        self.assistant.answer_run(caller, run_id, request, answer).await
    }
}

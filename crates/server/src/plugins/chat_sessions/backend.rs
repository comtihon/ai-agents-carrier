use std::sync::Arc;

use async_trait::async_trait;
use carrier_agents::concurrency::Slot;
use carrier_agents::conversations::{redact, Conversations, Talk, Turn};
use carrier_auth::directory::Directory;
use carrier_auth::policy::AuthorizationPolicy;
use carrier_auth::visibility::can_see;
use carrier_chat::{
    Admission, AgentBackend, AgentChoice, AgentLink, AgentOffer, Connection, ModelOffer, Numbered, Opened, Session,
    TurnSlot,
};
use carrier_core::model::{AgentDefinition, Caller, Owned, Permission};
use carrier_core::ports::Repository;
use carrier_core::{Error, Result, Value};
use chrono::{DateTime, Utc};

use super::updates::Translator;

const MAX_MODEL: usize = 200;

/// The agents of carrier on connected machines, as the chat knows agents.
pub struct MachineAgents {
    pub conversations: Conversations,
    pub agents: Arc<dyn Repository<AgentDefinition>>,
    pub directory: Arc<Directory>,
    pub policy: Arc<AuthorizationPolicy>,
}

/// An error can quote the agent or its machine, and is shown.
fn masked(error: Error) -> Error {
    error.map_text(redact)
}

#[async_trait]
impl AgentBackend for MachineAgents {
    async fn agents(&self, caller: &Caller) -> Result<Vec<AgentOffer>> {
        let all = self.agents.list().await?;
        let mut offers = Vec::new();
        for agent in all.iter().filter(|a| Conversations::supports(a) && can_see(caller, a.standing())) {
            let offer = self.conversations.offer(agent).await?;
            let models = offer.models.into_iter().map(|model| ModelOffer { id: model.value, name: model.name });
            offers.push(AgentOffer {
                id: agent.id.clone(),
                name: agent.name.clone(),
                models: models.collect(),
                can_start: offer.obstacle.is_none(),
                reason: offer.obstacle.as_deref().map(redact),
            });
        }
        Ok(offers)
    }

    /// Whoever sees an agent may use it, as in a workflow.
    async fn check(&self, caller: &Caller, choice: &AgentChoice) -> Result<()> {
        let agent = self.agents.get(&choice.id).await?.filter(|agent| can_see(caller, agent.standing()));
        let agent = agent.ok_or_else(|| Error::not_found("agent", &choice.id))?;
        if !Conversations::supports(&agent) {
            return Err(Error::Invalid(format!("agent '{}' does not run on a connected machine", choice.id)));
        }
        if choice.effort.is_some() {
            return Err(Error::Invalid("the effort of an agent cannot be chosen yet".into()));
        }
        if choice.model.as_ref().is_some_and(|model| model.trim().is_empty() || model.len() > MAX_MODEL) {
            return Err(Error::Invalid(format!("a model has a name of up to {MAX_MODEL} characters")));
        }
        Ok(())
    }

    async fn check_absent(&self, user: Option<&str>, choice: &AgentChoice) -> Result<()> {
        let caller = match user {
            Some(id) => {
                let subject = self.directory.absent(id).await.map_err(masked)?;
                let mut subject =
                    subject.ok_or_else(|| Error::Forbidden("carrier does not know the user any more".into()))?;
                // The settings may say something else about the roles by now.
                let verdict = self.policy.evaluate(&subject.roles);
                subject.is_super_admin = verdict.strict.contains(&Permission::SuperAdmin);
                let caller = Caller::User { subject, permissions: verdict.permissions };
                caller.require(Permission::ChatSessions)?;
                caller
            }
            None => Caller::System,
        };
        self.check(&caller, choice).await
    }

    async fn admit(&self, session: &Session, since: DateTime<Utc>, is_running: bool) -> Result<Admission> {
        let turn = self.conversations.turn(&session.id, &session.agent.id, since, is_running).await.map_err(masked)?;
        Ok(match turn {
            Turn::Granted(slot) => Admission::Granted(Box::new(Held(slot))),
            Turn::Queued => Admission::Queued,
            Turn::Away => Admission::Unreachable,
            Turn::Exhausted(why) => Admission::OutOfQuota(redact(&why)),
        })
    }

    async fn open(&self, session: &Session, place: Option<&Value>) -> Result<Opened> {
        let agent = &session.agent;
        let opened = self.conversations.open(&session.id, &agent.id, agent.model.as_deref(), place).await;
        let (talk, notes) = opened.map_err(masked)?;
        Ok(Opened { link: Box::new(Link::new(talk)), notes: notes.iter().map(|note| redact(note)).collect() })
    }

    async fn is_current(&self, session: &Session, place: &Value) -> Result<bool> {
        self.conversations.is_current(&session.agent.id, place).await.map_err(masked)
    }

    async fn resume(
        &self,
        session: &Session,
        place: &Value,
        connection: &Connection,
    ) -> Result<Option<Box<dyn AgentLink>>> {
        let found = self.conversations.resume(&session.id, &session.agent.id, place, connection.last_frame).await;
        Ok(found.map_err(masked)?.map(|talk| Box::new(Link::new(talk)) as _))
    }

    async fn end(&self, place: &Value) -> Result<Option<Value>> {
        self.conversations.end(place).await.map_err(masked)
    }
}

struct Held(Box<Slot>);

#[async_trait]
impl TurnSlot for Held {
    async fn release(mut self: Box<Self>) {
        self.0.release().await;
    }
}

struct Link {
    talk: Talk,
    translator: Translator,
}

impl Link {
    fn new(talk: Talk) -> Self {
        Self { talk, translator: Translator::default() }
    }
}

#[async_trait]
impl AgentLink for Link {
    fn connection(&self) -> (String, u64) {
        self.talk.connection()
    }

    fn place(&self) -> Value {
        self.talk.place()
    }

    async fn configure(&mut self, agent: &AgentChoice) -> Result<()> {
        match &agent.model {
            Some(model) => self.talk.set_model(model).await.map_err(masked),
            None => Ok(()),
        }
    }

    async fn prompt(&mut self, text: &str) -> Result<()> {
        self.talk.prompt(text).await.map_err(masked)
    }

    async fn interrupt(&mut self) -> Result<()> {
        self.talk.interrupt().await.map_err(masked)
    }

    async fn answer(&mut self, request: &Value, option: Option<&str>) -> Result<()> {
        self.talk.answer(request, option).await.map_err(masked)
    }

    async fn next(&mut self) -> Option<Numbered> {
        loop {
            if let Some(update) = self.translator.next() {
                return Some(update);
            }
            match self.talk.next().await {
                Some(heard) => self.translator.hear(heard),
                None => {
                    self.translator.end_text();
                    return self.translator.next();
                }
            }
        }
    }

    async fn close(self: Box<Self>) {
        self.talk.close().await;
    }
}

//! The assistant as an agent of `carrier-chat`: it answers in the sessions
//! that name no agent.
//!
//! Its "machine" is this process, so what it says has to outlive the process
//! some other way: the conversation keeps it until the session has it, see
//! [`super::thread::Progress`].

mod link;
mod teller;

use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use carrier_auth::directory::Directory;
use carrier_auth::policy::AuthorizationPolicy;
use carrier_chat::{
    Admission, AgentBackend, AgentChoice, AgentLink, AgentOffer, Answer, Chats, Connection, Opened, RunReport, Session,
    SessionRun, SessionState, TurnKind, TurnSlot,
};
use carrier_core::model::{Caller, Permission};
use carrier_core::{json, Error, Result, Value};
use carrier_net::mask::masker;
use chrono::{DateTime, Utc};

use self::link::Link;
use self::teller::Teller;
use super::allowed::Allowed;
use super::meter::{blocked, overspent, Meter, Standing};
use super::thread::Threads;
use super::tools::{Purpose, Tools};
use super::turn::Turn;
use super::work::{self, Follow, Said, Work};
use crate::app::{Base, Process};
use crate::plugins::management::{Ctx, Surface, Toolbox};
use crate::plugins::{absent_caller, Links};
use crate::sections::ChatSettings;

/// An error can quote what is stored or a server, and is shown.
fn masked(error: Error) -> Error {
    error.map_text(|text| masker().mask_text(text))
}

#[derive(Clone)]
pub struct Assistant {
    toolbox: Arc<Toolbox>,
    links: Arc<Links>,
    threads: Threads,
    meter: Meter,
    directory: Arc<Directory>,
    policy: Arc<AuthorizationPolicy>,
    /// Set once the process is built.
    process: Arc<OnceLock<Weak<Process>>>,
    /// The sessions it answers in. Set once they are built, with it.
    pub chats: Arc<OnceLock<Weak<Chats>>>,
    follow: Follow,
}

impl Assistant {
    pub fn new(base: &Base, toolbox: Arc<Toolbox>, links: Arc<Links>, process: Arc<OnceLock<Weak<Process>>>) -> Self {
        Self {
            toolbox,
            links,
            threads: Threads(base.store.repository()),
            meter: Meter::new(base.store.repository(), Arc::clone(&base.usage)),
            directory: Arc::clone(&base.directory),
            policy: Arc::clone(&base.policy),
            process,
            chats: Arc::default(),
            follow: Follow { runs: base.store.runs(), agents: Arc::clone(&base.agents) },
        }
    }

    fn process(&self) -> Result<Arc<Process>> {
        let process = self.process.get().and_then(Weak::upgrade);
        process.ok_or_else(|| Error::Unavailable("carrier is starting or stopping".into()))
    }

    /// Who wrote a message, with what they may do now.
    async fn writer(&self, user: Option<&str>) -> Result<Caller> {
        absent_caller(&self.directory, &self.policy, user, Permission::Write).await
    }

    /// Why there is no turn of `kind` for `caller` now, if a cap is used up.
    async fn refusal(&self, caller: &Caller, kind: TurnKind) -> Result<Option<String>> {
        let settings = self.process()?.services.admin_settings.get::<ChatSettings>().await?;
        let standings = self.meter.standings(&settings, caller.subject()).await?;
        let cap = match kind {
            TurnKind::Message => blocked(&standings),
            TurnKind::Result => overspent(&standings),
            TurnKind::Running => None,
        };
        Ok(cap.map(Standing::refusal))
    }

    /// A turn of `session` for a message of `user`, with the settings and
    /// permissions of now. `run`: to tell what came of it.
    async fn turn(&self, session: &str, user: Option<&str>, run: Option<&str>, teller: Teller) -> Result<Turn<Teller>> {
        let (process, caller) = (self.process()?, self.writer(user).await?);
        let settings = process.services.admin_settings.get::<ChatSettings>().await?;
        let allowed = Allowed::new(settings.tools_for(caller.subject()));
        let ctx = Ctx {
            app: Arc::clone(&process.services),
            inside: process.inside.clone(),
            links: Arc::clone(&self.links),
            caller,
            surface: Surface::Chat,
        };
        let chats = self.chats.get().and_then(Weak::upgrade);
        let chats = chats.ok_or_else(|| Error::Unavailable("carrier is stopping".into()))?;
        let purpose = match run {
            Some(_) => Purpose::Telling,
            None => Purpose::Session(Work { chats, session: session.to_owned(), rules: settings.work }),
        };
        Ok(Turn {
            threads: self.threads.clone(),
            meter: self.meter.clone(),
            settings,
            tools: Tools { toolbox: Arc::clone(&self.toolbox), ctx, allowed, purpose },
            listener: teller,
        })
    }
}

/// Nobody waits for a place: the engine has its own limits.
struct Place;

#[async_trait]
impl TurnSlot for Place {
    async fn release(self: Box<Self>) {}
}

#[async_trait]
impl AgentBackend for Assistant {
    async fn agents(&self, _: &Caller) -> Result<Vec<AgentOffer>> {
        Ok(Vec::new())
    }

    async fn check(&self, caller: &Caller, _: Option<&AgentChoice>) -> Result<()> {
        caller.require(Permission::Write)
    }

    async fn check_absent(&self, user: Option<&str>, _: Option<&AgentChoice>) -> Result<()> {
        self.writer(user).await.map(drop).map_err(masked)
    }

    /// Not a 429: trying again at once is of no use.
    async fn check_message(&self, caller: &Caller, _: Option<&AgentChoice>) -> Result<()> {
        self.refusal(caller, TurnKind::Message).await?.map_or(Ok(()), |why| Err(Error::Conflict(why)))
    }

    fn written(&self, _: Option<&AgentChoice>, text: String) -> String {
        masker().mask_text(&text)
    }

    /// Caps also hold up a message that waited, but not an answer that is going
    /// on. Nobody wrote a message for a result.
    async fn admit(&self, _: &Session, user: Option<&str>, _: DateTime<Utc>, kind: TurnKind) -> Result<Admission> {
        let waits = match kind {
            TurnKind::Message => "Your message waits, and is sent",
            TurnKind::Result => "What came of the work waits, and is told",
            TurnKind::Running => return Ok(Admission::Granted(Box::new(Place))),
        };
        let caller = self.writer(user).await.map_err(masked)?;
        if let Some(why) = self.refusal(&caller, kind).await.map_err(masked)? {
            return Ok(Admission::OutOfQuota(format!("{why}. {waits} when you write again after that.")));
        }
        Ok(Admission::Granted(Box::new(Place)))
    }

    async fn open(&self, session: &Session, _: Option<&Value>) -> Result<Opened> {
        let connection = uuid::Uuid::new_v4().to_string();
        let link = Link::new(self.clone(), session.id.clone(), connection, 0);
        Ok(Opened { link: Box::new(link), notes: Vec::new() })
    }

    /// Everything is read anew for each message.
    async fn is_current(&self, _: &Session, _: &Value) -> Result<bool> {
        Ok(true)
    }

    async fn resume(
        &self,
        session: &Session,
        _: &Value,
        connection: &Connection,
        entry: &str,
    ) -> Result<Option<Box<dyn AgentLink>>> {
        let link = Link::resume(self.clone(), &session.id, connection, entry).await.map_err(masked)?;
        Ok(Some(Box::new(link)))
    }

    /// There is no process to end. The conversation is of no use once the
    /// session is closed: what people read is the transcript.
    async fn end(&self, session: &Session, _: &Value) -> Result<Option<Value>> {
        if session.state == SessionState::Closed {
            self.threads.0.delete(&session.id).await?;
        }
        Ok(None)
    }

    async fn look_at_run(&self, run: &SessionRun) -> Result<Option<RunReport>> {
        self.follow.look(run).await
    }

    async fn answer_run(&self, caller: &Caller, run_id: &str, request: &str, answer: &Answer) -> Result<()> {
        // By the login token of whoever answers, as on the page of the run.
        let mut said = Said::from(answer);
        said.is_by_person = matches!(caller, Caller::User { .. });
        let services = &self.process()?.services;
        work::answer(services, caller, run_id, Some(request), said).await.map_err(masked)
    }
}

/// The same for every session: what there is to find is stored under its id.
fn place() -> Value {
    json!({ "assistant": true })
}

//! A machine whose agent says what the test tells it to. It outlives the
//! carrier processes that talk to it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use carrier_chat::{
    Access, Admission, AgentBackend, AgentChoice, AgentLink, AgentOffer, Answer, Chats, Connection, Entry, Message,
    NewChat, Numbered, Opened, Page, RunReport, Session, SessionRun, SessionState, Snapshot, TurnKind, TurnSlot,
    Update,
};
use carrier_core::model::{Caller, Ownership, Permission, Subject, TeamRole, Visibility};
use carrier_core::{json, Error, Result, Value};
use chrono::{DateTime, Utc};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::support::{op, World};

/// Each update is the last of so many frames; the others say nothing.
pub const FRAMES: u64 = 3;

pub const SECRET: &str = "hunter2";

#[derive(Default)]
pub struct Agent {
    /// What was said over each connection; `None` once it is gone.
    pub connections: Vec<Option<Vec<Update>>>,
    pub prompts: Vec<String>,
    /// For whom each of them was, by id, with the name of its author.
    pub writers: Vec<(Option<String>, Option<String>)>,
    /// Whether it was told that others than the owner write, for each.
    pub with_guests: Vec<bool>,
    pub answers: Vec<(Value, Option<String>)>,
    pub interrupts: usize,
    /// The place each opening started from.
    pub opened: Vec<Option<Value>>,
    pub resumed: usize,
    pub slots: usize,
    pub refuses_prompts: bool,
    /// Entries of the messages it got, when it knows them again.
    pub known: Option<Vec<String>>,
    /// Its socket is down: answers do not arrive, and that takes a while to see.
    pub is_deaf: bool,
    pub is_unreachable: bool,
    /// So many times it cannot be started right now.
    pub failing_starts: usize,
    /// Nobody may use it any more.
    pub is_forbidden: bool,
    /// By id: who of the others may not use it, and who used up their cap.
    pub denied: BTreeSet<String>,
    pub capped: BTreeSet<String>,
    /// The team of who is in one.
    pub teams: BTreeMap<String, String>,
    /// Whoever is not known any more.
    pub gone: BTreeSet<String>,
    /// The run belongs to them, and is not there for others.
    pub run_owner: Option<String>,
    /// The runs do not wait for an answer any more.
    pub is_answered: bool,
    /// Changes with its definition.
    pub version: u64,
    /// What became of the runs, by id.
    pub runs: BTreeMap<String, RunReport>,
    /// What was answered to them.
    pub run_answers: Vec<(String, String, Answer)>,
    /// How often it was asked about a run.
    pub looks: usize,
    /// Nobody may write more messages for now.
    pub is_capped: bool,
}

#[derive(Clone)]
pub struct Machine {
    agent: Arc<Mutex<Agent>>,
    changed: watch::Sender<()>,
    /// Connected to another process than the one with this handle.
    is_elsewhere: bool,
}

impl Default for Machine {
    fn default() -> Self {
        Self { agent: Arc::default(), changed: watch::Sender::new(()), is_elsewhere: false }
    }
}

impl Machine {
    /// As a process sees it that it is not connected to.
    pub fn elsewhere(&self) -> Self {
        Self { is_elsewhere: true, ..self.clone() }
    }

    pub fn agent(&self) -> MutexGuard<'_, Agent> {
        self.agent.lock().unwrap()
    }

    /// The agent says something over the newest connection.
    pub fn says(&self, update: Update) {
        self.agent().connections.last_mut().unwrap().as_mut().unwrap().push(update);
        self.changed.send_replace(());
    }

    pub fn writes(&self, text: &str) {
        self.says(Update::Text { text: text.into(), is_thought: false });
    }

    pub fn breaks(&self) {
        *self.agent().connections.last_mut().unwrap() = None;
        self.changed.send_replace(());
    }

    /// Somebody who may write, in their team of now.
    pub fn writer(&self, id: &str) -> Caller {
        let Caller::User { mut subject, .. } = user(id) else { unreachable!() };
        subject.name = Some(format!("{}{}", id[..1].to_uppercase(), &id[1..]));
        subject.team = self.agent().teams.get(id).map(|team| (team.clone(), TeamRole::Member));
        Caller::User { subject, permissions: [Permission::Read, Permission::Write].into() }
    }

    /// Put somebody in a team.
    pub fn joins(&self, id: &str, team: &str) {
        self.agent().teams.insert(id.into(), team.into());
    }

    fn link(&self, connection: usize, version: u64, seen: u64) -> Box<dyn AgentLink> {
        Box::new(Link { machine: self.clone(), connection, version, seen })
    }
}

struct Slot(Machine);

#[async_trait]
impl TurnSlot for Slot {
    async fn release(self: Box<Self>) {
        self.0.agent().slots -= 1;
    }
}

#[async_trait]
impl AgentBackend for Machine {
    async fn agents(&self, _: &Caller) -> Result<Vec<AgentOffer>> {
        Ok(Vec::new())
    }

    async fn check(&self, caller: &Caller, agent: Option<&AgentChoice>) -> Result<()> {
        if caller.subject().is_some_and(|subject| self.agent().denied.contains(&subject.id)) {
            return Err(Error::Forbidden("the permission 'chat_sessions' is missing".into()));
        }
        let id = agent.map_or("claude", |agent| &agent.id);
        let is_found = id == "claude" && !self.agent().is_forbidden;
        is_found.then_some(()).ok_or_else(|| Error::not_found("agent", id))
    }

    async fn check_absent(&self, id: Option<&str>, agent: Option<&AgentChoice>) -> Result<()> {
        self.check(&user(id.expect("everybody in these tests is known")), agent).await
    }

    /// The assistant must not see [`SECRET`].
    fn written(&self, agent: Option<&AgentChoice>, text: String) -> String {
        if agent.is_some() {
            return text;
        }
        text.replace(SECRET, "****")
    }

    async fn admit(&self, _: &Session, user: Option<&str>, _: DateTime<Utc>, kind: TurnKind) -> Result<Admission> {
        let mut agent = self.agent();
        let is_capped = agent.is_capped || user.is_some_and(|user| agent.capped.contains(user));
        if is_capped && kind == TurnKind::Message {
            return Ok(Admission::OutOfQuota("Too many messages".into()));
        }
        if agent.is_unreachable || self.is_elsewhere {
            return Ok(Admission::Unreachable);
        }
        agent.slots += 1;
        Ok(Admission::Granted(Box::new(Slot(self.clone()))))
    }

    async fn open(&self, _: &Session, place: Option<&Value>) -> Result<Opened> {
        let mut agent = self.agent();
        if agent.failing_starts > 0 {
            agent.failing_starts -= 1;
            return Err(Error::Unavailable("the machine is busy".into()));
        }
        agent.opened.push(place.cloned());
        agent.connections.push(Some(Vec::new()));
        Ok(Opened { link: self.link(agent.connections.len() - 1, agent.version, 0), notes: Vec::new() })
    }

    async fn is_current(&self, _: &Session, place: &Value) -> Result<bool> {
        Ok(place["version"] == self.agent().version)
    }

    async fn resume(
        &self,
        _: &Session,
        place: &Value,
        connection: &Connection,
        _: &str,
    ) -> Result<Option<Box<dyn AgentLink>>> {
        let version = place["version"].as_u64().unwrap();
        let index: usize = connection.id.parse().unwrap();
        let mut agent = self.agent();
        agent.resumed += 1;
        Ok(agent.connections[index].is_some().then(|| self.link(index, version, connection.last_frame / FRAMES)))
    }

    async fn end(&self, _: &Session, place: &Value) -> Result<Option<Value>> {
        let mut agent = self.agent();
        if agent.is_unreachable || self.is_elsewhere {
            return Ok(Some(place.clone()));
        }
        let index = usize::try_from(place["connection"].as_u64().unwrap()).unwrap();
        agent.connections[index] = None;
        Ok(None)
    }

    async fn look_at_run(&self, run: &SessionRun) -> Result<Option<RunReport>> {
        let mut agent = self.agent();
        agent.looks += 1;
        // Without an end a follower that never rests would hang the test.
        let may_repeat = agent.looks < 5_000;
        let is_news = |report: &&RunReport| report.mark != run.mark || (report.mark.is_empty() && may_repeat);
        Ok(agent.runs.get(&run.run_id).filter(is_news).cloned())
    }

    async fn answer_run(&self, caller: &Caller, run_id: &str, request: &str, answer: &Answer) -> Result<()> {
        let owner = self.agent().run_owner.clone();
        if owner.is_some_and(|owner| caller.subject().is_none_or(|subject| subject.id != owner)) {
            return Err(Error::not_found("run", run_id));
        }
        if self.agent().is_answered {
            return Err(Error::Conflict("the work does not wait for this answer any more".into()));
        }
        self.agent().run_answers.push((run_id.into(), request.into(), answer.clone()));
        Ok(())
    }
}

/// The rules of carrier in short.
#[async_trait]
impl Access for Machine {
    async fn person(&self, id: &str) -> Result<Caller> {
        if self.agent().gone.contains(id) {
            return Err(Error::Forbidden("nobody knows them".into()));
        }
        Ok(self.writer(id))
    }

    fn can_see(&self, caller: &Caller, ownership: &Ownership) -> bool {
        let team = || caller.subject().and_then(|subject| subject.team.as_ref()).map(|(team, _)| team);
        match ownership.visibility {
            Visibility::Public => true,
            Visibility::Team => team().is_some() && team() == ownership.team_id.as_ref(),
            Visibility::Private => panic!("a private session is nobody's business"),
        }
    }

    fn can_manage(&self, caller: &Caller, _: &Ownership) -> bool {
        caller.has(Permission::SuperAdmin)
    }

    async fn team_to_share(&self, caller: &Caller, requested: Option<&str>, _: Option<&str>) -> Result<String> {
        let own = caller.subject().and_then(|subject| subject.team.as_ref()).map(|(team, _)| team.clone());
        let team = requested.map(str::to_owned).or(own);
        team.ok_or_else(|| Error::Invalid("they are in no team".into()))
    }
}

struct Link {
    machine: Machine,
    connection: usize,
    version: u64,
    seen: u64,
}

#[async_trait]
impl AgentLink for Link {
    fn connection(&self) -> (String, u64) {
        (self.connection.to_string(), 0)
    }

    fn place(&self) -> Value {
        json!({"connection": self.connection, "version": self.version})
    }

    async fn configure(&mut self, _: &AgentChoice) -> Result<()> {
        Ok(())
    }

    async fn prompt(&mut self, message: &Message<'_>) -> Result<()> {
        let mut agent = self.machine.agent();
        if agent.refuses_prompts {
            return Err(Error::Unavailable("the machine went away".into()));
        }
        if let Some(known) = &mut agent.known {
            if known.iter().any(|entry| entry == message.entry) {
                return Ok(());
            }
            known.push(message.entry.into());
        }
        agent.prompts.push(message.text.into());
        agent.with_guests.push(message.has_guests);
        agent.writers.push((message.user.map(Into::into), message.author.map(|author| author.name.clone())));
        Ok(())
    }

    fn knows_messages(&self) -> bool {
        self.machine.agent().known.is_some()
    }

    async fn interrupt(&mut self) -> Result<()> {
        self.machine.agent().interrupts += 1;
        Ok(())
    }

    async fn answer(&mut self, request: &Value, answer: Option<&Answer>) -> Result<()> {
        if self.machine.agent().is_deaf {
            tokio::time::sleep(Duration::from_secs(10)).await;
            return Err(Error::Unavailable("the machine does not answer".into()));
        }
        let told = answer.map(|answer| match answer {
            Answer::Permission { answer } => answer.clone(),
            Answer::Question { answers } => answers.join(", "),
        });
        self.machine.agent().answers.push((request.clone(), told));
        Ok(())
    }

    async fn next(&mut self) -> Option<Numbered> {
        let mut changed = self.machine.changed.subscribe();
        loop {
            {
                let agent = self.machine.agent();
                let said = agent.connections[self.connection].as_ref()?;
                if let Some(update) = said.get(usize::try_from(self.seen).unwrap()) {
                    self.seen += 1;
                    return Some(Numbered { frame: self.seen * FRAMES, update: update.clone() });
                }
            }
            changed.changed().await.ok()?;
        }
    }

    async fn close(self: Box<Self>) {
        self.machine.agent().connections[self.connection] = None;
    }
}

pub fn user(id: &str) -> Caller {
    let subject = Subject {
        id: id.into(),
        name: None,
        email: None,
        is_super_admin: false,
        team: None,
        roles: Default::default(),
        approvals: Default::default(),
    };
    Caller::User { subject, permissions: Default::default() }
}

/// A carrier process.
pub struct Process {
    pub chats: Arc<Chats>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl Process {
    pub fn start(world: &World, machine: &Machine) -> Self {
        let (values, leases) = (world.store.key_values(), world.store.leases());
        let (backend, access) = (Arc::new(machine.clone()), Arc::new(machine.clone()));
        let chats = Arc::new(Chats::new(world.stores.clone(), values, leases, backend, access));
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(Arc::clone(&chats).run(async move {
            let _ = stopped.await;
        }));
        Self { chats, stop: Some(stop), task }
    }

    pub async fn stop(mut self) {
        self.stop.take().unwrap().send(()).unwrap();
        self.task.await.unwrap();
    }

    pub async fn session(&self) -> String {
        let agent = AgentChoice { id: "claude".into(), model: None, effort: None };
        let new = NewChat { title: "Start-up".into(), agent: Some(agent), ..NewChat::default() };
        self.begin(new).await
    }

    /// One that names no agent.
    pub async fn assistant(&self) -> String {
        self.begin(NewChat::default()).await
    }

    async fn begin(&self, new: NewChat) -> String {
        let made = self.chats.create(&user("anna"), &op("create"), new).await.unwrap();
        made.session.session.id
    }

    pub async fn send(&self, id: &str, text: &str, now: bool) -> Entry {
        self.chats.send(&user("anna"), id, &op(text), text.into(), now).await.unwrap()
    }

    pub async fn snapshot(&self, id: &str) -> Snapshot {
        self.chats.get(&user("anna"), id).await.unwrap()
    }

    pub async fn entries(&self, id: &str) -> Vec<Entry> {
        self.chats.entries(&user("anna"), id, Page::After(0), 100).await.unwrap()
    }

    pub async fn reaches(&self, id: &str, state: SessionState) {
        for _ in 0..2_000 {
            if self.snapshot(id).await.session.session.state == state {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("never {state:?}: {:?}", self.snapshot(id).await);
    }
}

/// Wait until the agent is as `expected`. The clock of the tests is paused, so
/// this takes no time.
pub async fn until(machine: &Machine, what: &str, expected: impl Fn(&Agent) -> bool) {
    for _ in 0..2_000 {
        if expected(&machine.agent()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never: {what}");
}

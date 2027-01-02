//! A machine whose agent says what the test tells it to. It outlives the
//! carrier processes that talk to it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use carrier_chat::{
    Admission, AgentBackend, AgentChoice, AgentLink, AgentOffer, Answer, Chats, Connection, Entry, Message, NewChat,
    Numbered, Opened, Page, RunReport, Session, SessionRun, SessionState, Snapshot, TurnKind, TurnSlot, Update,
};
use carrier_core::model::{Caller, Subject};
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

    async fn check(&self, _: &Caller, agent: Option<&AgentChoice>) -> Result<()> {
        let id = agent.map_or("claude", |agent| &agent.id);
        let is_found = id == "claude" && !self.agent().is_forbidden;
        is_found.then_some(()).ok_or_else(|| Error::not_found("agent", id))
    }

    async fn check_absent(&self, id: Option<&str>, agent: Option<&AgentChoice>) -> Result<()> {
        assert_eq!(id, Some("anna"));
        self.check(&user("anna"), agent).await
    }

    /// The assistant must not see [`SECRET`].
    fn written(&self, agent: Option<&AgentChoice>, text: String) -> String {
        if agent.is_some() {
            return text;
        }
        text.replace(SECRET, "****")
    }

    async fn admit(&self, _: &Session, _: Option<&str>, _: DateTime<Utc>, kind: TurnKind) -> Result<Admission> {
        let mut agent = self.agent();
        if agent.is_capped && kind == TurnKind::Message {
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

    async fn answer_run(&self, _: &Caller, run_id: &str, request: &str, answer: &Answer) -> Result<()> {
        self.agent().run_answers.push((run_id.into(), request.into(), answer.clone()));
        Ok(())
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
        let chats = Arc::new(Chats::new(world.stores.clone(), values, leases, Arc::new(machine.clone())));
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

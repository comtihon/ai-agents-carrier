//! Holds one session: sends the messages, stores what the agent says, passes
//! answers on.
//!
//! It does what the stored session asks for, whoever wrote that: a request in
//! this process or another one, or a follower that died. So a restart needs no
//! special treatment, and a request needs no way to the process that follows.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::{Error, Result, Value};
use chrono::{TimeDelta, Utc};
use tokio::time::Instant;

use crate::backend::{Admission, AgentBackend, AgentLink, End, Numbered, Opened, TurnSlot, Update};
use crate::changes::{Change, Frame, ToolUpdate};
use crate::chat::{Chat, TurnEnd};
use crate::chats::OpenChat;
use crate::entry::{EntryKind, NoticeLevel, ToolCall, ToolKind, ToolStatus};
use crate::lease::Lease;
use crate::session::{Ask, OpenText, OpenTool, SessionState, StoredSession, Threads, Turn, Work};

/// Text is stored at most this often; until then the proxy still has it.
const STORE_EVERY: Duration = Duration::from_millis(500);
/// How soon a request made in another process is noticed.
pub(crate) const LOOK_EVERY: Duration = Duration::from_secs(2);
/// An agent nobody writes to is ended, and started again when needed.
const IDLE: Duration = Duration::from_secs(15 * 60);
/// How long an agent may take to end a turn it was asked to end.
const CANCEL_GRACE: Duration = Duration::from_secs(60);
/// Updates kept in memory at most, however fast they come.
const MAX_BATCH: usize = 500;

/// How long a message waits for an agent that cannot be started right now,
/// before the person is told.
const START_WITHIN: TimeDelta = TimeDelta::minutes(10);

const LOST: &str = "The connection to the agent was lost, and with it the rest of this turn. Write again to go on.";
const UNSENT: &str = "Carrier was interrupted while it sent this message. Send it again.";
const DENIED: &str = "This message was not sent, because you may not use the agent now";
const OUTSIDE: &str = "Between two turns the agent asked for a permission, and carrier refused it";
const STUBBORN: &str = "The agent did not stop when asked, so it was ended.";

struct Live {
    link: Box<dyn AgentLink>,
    /// Of the connection, see [`crate::Connection`].
    number: u32,
    /// The last frame that was taken over, if only into the batch.
    seen: u64,
}

enum Next {
    /// The session changed: look at it again.
    Look,
    Listen,
    Leave,
}

/// What an inserted entry means for later updates.
enum Role {
    Text { is_thought: bool },
    Tool { call: String, is_running: bool },
    Ask(Ask),
    Notice,
}

pub(crate) struct Follower {
    open: Arc<OpenChat>,
    backend: Arc<dyn AgentBackend>,
    lease: Lease,
    live: Option<Live>,
    /// Held for exactly as long as a turn goes on.
    slot: Option<Box<dyn TurnSlot>>,
    /// As stored, plus what `batch` changes.
    threads: Threads,
    batch: Vec<Frame>,
    store_at: Option<Instant>,
    /// Set once the agent was asked to stop.
    stop_by: Option<Instant>,
    idle_since: Instant,
}

impl Follower {
    pub fn new(open: Arc<OpenChat>, backend: Arc<dyn AgentBackend>, lease: Lease) -> Self {
        Self {
            open,
            backend,
            lease,
            live: None,
            slot: None,
            threads: Threads::default(),
            batch: Vec::new(),
            store_at: None,
            stop_by: None,
            idle_since: Instant::now(),
        }
    }

    /// Follow until there is nothing to do, or another process has the
    /// session.
    pub async fn run(mut self) {
        let lost = self.lease.lost();
        let ended = tokio::select! {
            ended = self.follow() => ended,
            () = lost => Err(Error::Conflict("another process follows this session now".into())),
        };
        if let Err(error) = ended {
            tracing::warn!(session = self.chat().id(), %error, "stopped following a chat session");
        }
        self.free_slot().await;
        self.lease.release().await;
    }

    fn chat(&self) -> &Chat {
        &self.open.chat
    }

    async fn follow(&mut self) -> Result<()> {
        loop {
            let stored = self.chat().look().await?;
            match self.act(&stored).await? {
                Next::Look => {}
                Next::Listen => self.listen().await?,
                Next::Leave => return Ok(()),
            }
        }
    }

    /// Do what the session asks for.
    async fn act(&mut self, stored: &StoredSession) -> Result<Next> {
        if let Some(turn) = stored.work.turn.as_ref().filter(|_| stored.is_closed()) {
            self.cut(SessionState::Closed, None, !turn.is_sent).await?;
            return Ok(Next::Look);
        }
        let Some(turn) = &stored.work.turn else {
            if stored.wants_turn() {
                return self.begin(stored).await;
            }
            if self.live.is_some() && !stored.is_closed() && self.idle_since.elapsed() < IDLE {
                return Ok(Next::Listen);
            }
            self.hang_up().await;
            if stored.work.must_end {
                return self.end_agent(&stored.work.place).await;
            }
            return Ok(Next::Leave);
        };
        if self.live.is_none() {
            return self.take_up(stored, turn).await;
        }
        let is_interrupted = turn.interrupted.is_some();
        self.pass_answers(&stored.work, is_interrupted).await?;
        if let Some(live) = self.live.as_mut().filter(|_| is_interrupted && self.stop_by.is_none()) {
            self.stop_by = Some(Instant::now() + CANCEL_GRACE);
            if let Err(error) = live.link.interrupt().await {
                tracing::info!(session = self.chat().id(), %error, "could not interrupt the agent");
            }
        }
        Ok(Next::Listen)
    }

    /// End an agent that no follower holds. The machine may be connected to
    /// another process, which then does this.
    async fn end_agent(&mut self, place: &Value) -> Result<Next> {
        let rest = self.backend.end(place).await?;
        let next = if rest.is_none() { Next::Look } else { Next::Leave };
        self.chat().ended(place, rest).await?;
        Ok(next)
    }

    /// Go on with a turn that an earlier follower left.
    async fn take_up(&mut self, stored: &StoredSession, turn: &Turn) -> Result<Next> {
        // An agent that has to stop is told so if it can be reached: by another
        // process perhaps, or here once its machine is back from a restart.
        // Later the turn ends without, and the agent when it can be reached.
        let over_for = turn.interrupted.and_then(|since| (Utc::now() - since).to_std().ok());
        let is_over = over_for.is_some_and(|time| time >= CANCEL_GRACE);
        match self.backend.admit(&stored.session, Utc::now(), true).await {
            Ok(Admission::Granted(slot)) => self.slot = Some(slot),
            Err(error) if !is_over => return Err(error),
            Ok(_) if !is_over => return Ok(Next::Leave),
            _ => {
                self.cut(SessionState::Idle, None, !turn.is_sent).await?;
                return Ok(Next::Look);
            }
        }
        let resumed = match &stored.connection {
            Some(connection) => {
                let link = match self.backend.resume(&stored.session, &stored.work.place, connection).await {
                    Err(error) if !is_over => return Err(error),
                    link => link.ok().flatten(),
                };
                link.map(|link| Live { link, number: connection.number, seen: connection.last_frame })
            }
            None => None,
        };
        self.live = resumed;
        self.threads = stored.work.threads.clone();
        if !turn.is_sent {
            // Whether the agent has it cannot be told, and it must not do the
            // work twice. Ending the agent is the one way to be sure.
            self.cut(SessionState::Failed, Some((NoticeLevel::Warning, UNSENT)), true).await?;
        } else if self.live.is_none() {
            self.cut(SessionState::Failed, Some((NoticeLevel::Error, LOST)), false).await?;
        }
        Ok(Next::Look)
    }

    /// Send the next message.
    async fn begin(&mut self, stored: &StoredSession) -> Result<Next> {
        let Some(next) = stored.work.queue.first() else { return Ok(Next::Look) };
        // It may have waited for days.
        match self.backend.check_absent(stored.user(), &stored.session.agent).await {
            Ok(()) => {}
            Err(error @ (Error::NotFound(_) | Error::Forbidden(_) | Error::Invalid(_))) => {
                self.chat().hold(SessionState::Failed, NoticeLevel::Error, format!("{DENIED}: {error}")).await?;
                return Ok(Next::Look);
            }
            // Not known now: the message waits.
            Err(error) => return Err(error),
        }
        match self.backend.admit(&stored.session, next.at, false).await {
            Ok(Admission::Granted(slot)) => self.slot = Some(slot),
            Ok(Admission::Queued) => return Ok(Next::Listen),
            Ok(Admission::Unreachable) => return Ok(Next::Leave),
            Ok(Admission::OutOfQuota(why)) => {
                self.chat().hold(SessionState::OutOfQuota, NoticeLevel::Warning, why).await?;
                return Ok(Next::Look);
            }
            Err(error) if error.is_transient() => return Err(error),
            Err(error) => {
                self.chat().hold(SessionState::Failed, NoticeLevel::Error, shown(&error)).await?;
                return Ok(Next::Look);
            }
        }
        self.store().await?;
        if let Err(error) = self.prepare(stored).await? {
            self.hang_up().await;
            self.free_slot().await;
            if error.is_transient() && Utc::now() - next.at < START_WITHIN {
                return Err(error);
            }
            self.chat().hold(SessionState::Failed, NoticeLevel::Error, shown(&error)).await?;
            return Ok(Next::Look);
        }
        let text = self.chat().whole_text(&next.entry).await?;
        let Some(place) = self.live.as_ref().map(|live| live.link.place()) else { return Ok(Next::Look) };
        if !self.chat().begin_turn(&next.entry, &place).await? {
            self.free_slot().await;
            return Ok(Next::Look);
        }
        self.threads = Threads::default();
        let Some(live) = &mut self.live else { return Ok(Next::Look) };
        match live.link.prompt(&text).await {
            Ok(()) => self.chat().sent(&next.entry).await?,
            Err(error) => {
                let why = shown(&error);
                self.cut(SessionState::Failed, Some((NoticeLevel::Error, &why)), true).await?;
            }
        }
        Ok(Next::Look)
    }

    /// Have an agent as the session wants it. The inner error is the
    /// backend's, for the person to read.
    async fn prepare(&mut self, stored: &StoredSession) -> Result<Result<()>> {
        if let Some(place) = self.live.as_ref().map(|live| live.link.place()) {
            match self.backend.is_current(&stored.session, &place).await {
                Ok(true) => {}
                Ok(false) => self.hang_up().await,
                Err(error) => return Ok(Err(error)),
            }
        }
        if self.live.is_none() {
            let Opened { link, notes } = match self.backend.open(&stored.session, stored.place()).await {
                Ok(opened) => opened,
                Err(error) => return Ok(Err(error)),
            };
            let (id, received) = link.connection();
            let connection = self.chat().connect_at(&id, received, Some(&link.place())).await?;
            self.threads = Threads::default();
            self.live = Some(Live { link, number: connection.number, seen: connection.last_frame });
            for note in notes {
                self.chat().remember(NoticeLevel::Info, note).await?;
            }
        }
        let Some(live) = &mut self.live else { return Ok(Ok(())) };
        Ok(live.link.configure(&stored.session.agent).await)
    }

    /// Give the agent the answers it waits for. In a turn that is to end,
    /// questions without one are called off, as the protocol asks for.
    async fn pass_answers(&mut self, work: &Work, call_off: bool) -> Result<()> {
        for ask in &work.asks {
            let Some(answer) = self.chat().answer_to(&ask.entry, call_off).await? else { continue };
            let Some(live) = &mut self.live else { return Ok(()) };
            match live.link.answer(&ask.request, answer.as_deref()).await {
                Ok(()) => self.chat().passed_on(&ask.entry).await?,
                // The connection is going; if it stays, this is tried again.
                // Not the next one now: each may take a while, and the person
                // may want to end the turn.
                Err(error) => {
                    tracing::info!(session = self.chat().id(), %error, "an answer did not reach the agent");
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Store what the agent says until the session has to be looked at.
    async fn listen(&mut self) -> Result<()> {
        let look_at = Instant::now() + LOOK_EVERY;
        loop {
            let (store_at, stop_by) = (self.store_at, self.stop_by);
            let heard = tokio::select! {
                heard = next(&mut self.live) => heard,
                () = self.open.nudge.notified() => return Ok(()),
                () = tokio::time::sleep_until(look_at) => return Ok(()),
                () = until(store_at) => {
                    self.store().await?;
                    continue;
                }
                () = until(stop_by) => {
                    return self.cut(SessionState::Idle, Some((NoticeLevel::Warning, STUBBORN)), false).await;
                }
            };
            match heard {
                Some(said) => {
                    if self.hear(said).await? {
                        return Ok(());
                    }
                }
                None if self.chat().look().await?.work.turn.is_some() => {
                    return self.cut(SessionState::Failed, Some((NoticeLevel::Error, LOST)), false).await;
                }
                None => {
                    self.store().await?;
                    // Or another follower took the connection over.
                    if self.lease.is_held().await {
                        self.hang_up().await;
                    }
                    self.live = None;
                    return Ok(());
                }
            }
        }
    }

    /// True when the turn is over.
    async fn hear(&mut self, Numbered { frame, update }: Numbered) -> Result<bool> {
        let (kind, role) = match update {
            Update::Text { text, is_thought } => {
                let open = self.threads.text.as_ref().filter(|open| open.is_thought == is_thought);
                if let Some(entry) = open.map(|open| open.entry.clone()) {
                    self.change(frame, entry, Change::Append(text)).await?;
                    return Ok(false);
                }
                let kind = match is_thought {
                    true => EntryKind::Thought { text, is_open: true },
                    false => EntryKind::Agent { text, is_open: true },
                };
                (kind, Role::Text { is_thought })
            }
            Update::Tool { call, change } => {
                let is_over = matches!(change.status, Some(ToolStatus::Completed | ToolStatus::Failed));
                if let Some(tool) = self.threads.tools.iter_mut().find(|tool| tool.call == call) {
                    tool.is_running &= !is_over;
                    let entry = tool.entry.clone();
                    self.change(frame, entry, Change::Tool(change)).await?;
                    return Ok(false);
                }
                (EntryKind::Tool(tool_call(change)), Role::Tool { call, is_running: !is_over })
            }
            // Nobody may be there, and the next message must not wait for it.
            Update::Ask { request, title, .. } if self.slot.is_none() => {
                if let Some(live) = &mut self.live {
                    if let Err(error) = live.link.answer(&request, None).await {
                        tracing::info!(session = self.chat().id(), %error, "a refusal did not reach the agent");
                    }
                }
                let text = format!("{OUTSIDE}: {title}");
                (EntryKind::Notice { level: NoticeLevel::Info, text }, Role::Notice)
            }
            Update::Ask { request, title, options } => {
                let kind = EntryKind::Permission { title, options, answer: None, answered_by: None };
                (kind, Role::Ask(Ask { entry: String::new(), request }))
            }
            Update::Notice { level, text } => (EntryKind::Notice { level, text }, Role::Notice),
            Update::Ended(end) => {
                self.store().await?;
                let received = self.live.as_ref().map(|live| (live.number, frame));
                let end = TurnEnd::from(end);
                if end.must_end {
                    self.hang_up().await;
                }
                self.chat().end_turn(&end, received).await?;
                self.turn_is_over().await;
                return Ok(true);
            }
        };
        self.insert(frame, kind, role).await?;
        Ok(false)
    }

    async fn change(&mut self, number: u64, entry: String, change: Change) -> Result<()> {
        self.take(Frame { number, updates: vec![(entry, change)], ..Frame::default() });
        self.store_at.get_or_insert_with(|| Instant::now() + STORE_EVERY);
        if self.batch.len() >= MAX_BATCH {
            self.store().await?;
        }
        Ok(())
    }

    /// Stored at once: later updates need the id of the entry.
    async fn insert(&mut self, number: u64, kind: EntryKind, role: Role) -> Result<()> {
        let finished = self.threads.text.take().map(|open| (open.entry, Change::Finish));
        self.take(Frame { number, updates: finished.into_iter().collect(), inserts: vec![kind] });
        self.store_with(role).await
    }

    /// Numbers that were skipped are frames without an update, as the link
    /// promises, and go along empty.
    fn take(&mut self, frame: Frame) {
        if let Some(live) = &mut self.live {
            let empty = (live.seen + 1..frame.number).map(|number| Frame { number, ..Frame::default() });
            self.batch.extend(empty);
            live.seen = frame.number;
        }
        self.batch.push(frame);
    }

    async fn store(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        self.store_with(Role::Notice).await
    }

    async fn store_with(&mut self, role: Role) -> Result<()> {
        self.store_at = None;
        let batch = std::mem::take(&mut self.batch);
        let Some(number) = self.live.as_ref().map(|live| live.number) else { return Ok(()) };
        let threads = &self.threads;
        let inserted = self
            .chat()
            .apply_and(number, &batch, |inserted, stored| {
                let work = &mut stored.work;
                work.threads.clone_from(threads);
                let Some(entry) = inserted.last() else { return };
                role.take(&mut work.threads, &entry.id);
                if let Role::Ask(Ask { request, .. }) = &role {
                    if !work.asks.iter().any(|ask| ask.entry == entry.id) {
                        work.asks.push(Ask { entry: entry.id.clone(), request: request.clone() });
                    }
                }
            })
            .await?;
        if let Some(entry) = inserted.last() {
            role.take(&mut self.threads, &entry.id);
        }
        Ok(())
    }

    /// End the turn without the agent's word for it, and the agent as well.
    async fn cut(
        &mut self,
        state: SessionState,
        notice: Option<(NoticeLevel, &str)>,
        is_undelivered: bool,
    ) -> Result<()> {
        // A connection also ends here because another follower took it over.
        if !self.lease.is_held().await {
            return Err(Error::Conflict("another process follows this session now".into()));
        }
        self.store().await?;
        self.hang_up().await;
        let notice = notice.map(|(level, text)| (level, text.to_owned()));
        self.chat().end_turn(&TurnEnd { state, notice, is_undelivered, must_end: true }, None).await?;
        self.turn_is_over().await;
        Ok(())
    }

    async fn turn_is_over(&mut self) {
        self.stop_by = None;
        self.threads = Threads::default();
        self.idle_since = Instant::now();
        self.free_slot().await;
    }

    async fn free_slot(&mut self) {
        if let Some(slot) = self.slot.take() {
            slot.release().await;
        }
    }

    async fn hang_up(&mut self) {
        if let Some(live) = self.live.take() {
            live.link.close().await;
        }
    }
}

impl Role {
    fn take(&self, threads: &mut Threads, entry: &str) {
        let entry = entry.to_owned();
        match self {
            Self::Text { is_thought } => threads.text = Some(OpenText { entry, is_thought: *is_thought }),
            Self::Tool { call, is_running } => {
                threads.tools.push(OpenTool { call: call.clone(), entry, is_running: *is_running });
            }
            Self::Ask(_) | Self::Notice => {}
        }
    }
}

impl From<End> for TurnEnd {
    fn from(end: End) -> Self {
        let (state, notice) = match end {
            End::Done => (SessionState::Idle, None),
            End::Cancelled => (SessionState::Idle, Some((NoticeLevel::Info, "Interrupted.".to_owned()))),
            End::OutOfQuota(why) => (SessionState::OutOfQuota, Some((NoticeLevel::Warning, why))),
            End::Failed(why) => (SessionState::Failed, Some((NoticeLevel::Error, why))),
        };
        // Its process may have died, and then it would fail every time.
        let must_end = state == SessionState::Failed;
        Self { state, notice, is_undelivered: false, must_end }
    }
}

fn tool_call(change: ToolUpdate) -> ToolCall {
    ToolCall {
        title: change.title.unwrap_or_else(|| "tool".into()),
        tool_kind: change.tool_kind.unwrap_or(ToolKind::Other),
        status: change.status.unwrap_or(ToolStatus::Pending),
        input: change.input.unwrap_or_default(),
        output: change.output.unwrap_or_default(),
        diff_files: change.diff_files.unwrap_or_default(),
    }
}

/// An internal error is for the log, not for the transcript.
fn shown(error: &Error) -> String {
    if let Error::Internal(cause) = error {
        tracing::error!(%cause, "an agent could not work for a chat session");
        return "The agent could not be started: carrier had an internal error.".into();
    }
    error.to_string()
}

async fn next(live: &mut Option<Live>) -> Option<Numbered> {
    match live {
        Some(live) => live.link.next().await,
        None => std::future::pending().await,
    }
}

async fn until(moment: Option<Instant>) {
    match moment {
        Some(moment) => tokio::time::sleep_until(moment).await,
        None => std::future::pending().await,
    }
}

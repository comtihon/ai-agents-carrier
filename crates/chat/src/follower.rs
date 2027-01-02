//! Holds one session: sends the messages, stores what the agent says, passes
//! answers on.
//!
//! It does what the stored session asks for, whoever wrote that: a request in
//! this process or another one, or a follower that died. So a restart needs no
//! special treatment, and a request needs no way to the process that follows.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::{Error, Result};
use chrono::{TimeDelta, Utc};
use tokio::time::Instant;

use crate::access::Rules;
use crate::backend::{Admission, AgentBackend, AgentLink, End, Message, Numbered, Opened, TurnKind, TurnSlot, Update};
use crate::changes::Frame;
use crate::chat::{Chat, TurnEnd};
use crate::chats::OpenChat;
use crate::entry::{EntryKind, NoticeLevel};
use crate::lease::Lease;
use crate::session::{Queued, SessionState, StoredSession, Threads, Turn};

mod hearing;

/// Text is stored at most this often; until then the proxy still has it.
const STORE_EVERY: Duration = Duration::from_millis(500);
/// How soon a request made in another process is noticed.
pub(crate) const LOOK_EVERY: Duration = Duration::from_secs(2);
/// How soon a change of a run is noticed.
const LOOK_AT_RUNS_EVERY: Duration = Duration::from_secs(1);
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
const ENDED: &str = "This turn was ended, because whoever it was for may not use this chat any more.";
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

pub(crate) struct Follower {
    open: Arc<OpenChat>,
    backend: Arc<dyn AgentBackend>,
    rules: Rules,
    lease: Lease,
    /// Whose message the turn answers, by id.
    writer: Option<String>,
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
    pub fn new(open: Arc<OpenChat>, rules: Rules, lease: Lease) -> Self {
        Self {
            open,
            backend: Arc::clone(&rules.backend),
            rules,
            lease,
            writer: None,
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
            if self.look_at_runs(&stored).await? {
                continue;
            }
            match self.act(&stored).await? {
                Next::Look => {}
                Next::Listen => {
                    let look_in = if stored.has_open_runs() { LOOK_AT_RUNS_EVERY } else { LOOK_EVERY };
                    self.listen(look_in).await?;
                }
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
                return self.end_agent(stored).await;
            }
            return Ok(if stored.has_open_runs() { Next::Listen } else { Next::Leave });
        };
        if turn.interrupted.is_none() && !self.may_go_on(stored, turn).await? {
            self.cut(SessionState::Idle, Some((NoticeLevel::Warning, ENDED)), !turn.is_sent).await?;
            return Ok(Next::Look);
        }
        if self.live.is_none() {
            return self.take_up(stored, turn).await;
        }
        if stored.waits_for_person() && !stored.has_open_runs() {
            // What the person does is stored, and then the session is taken up.
            self.store().await?;
            self.live = None;
            return Ok(Next::Leave);
        }
        let is_interrupted = turn.interrupted.is_some();
        self.pass_answers(stored, is_interrupted).await?;
        if let Some(live) = self.live.as_mut().filter(|_| is_interrupted && self.stop_by.is_none()) {
            self.stop_by = Some(Instant::now() + CANCEL_GRACE);
            if let Err(error) = live.link.interrupt().await {
                tracing::info!(session = self.chat().id(), %error, "could not interrupt the agent");
            }
        }
        Ok(Next::Listen)
    }

    /// Whether the one a turn of a shared session is for may still have it.
    /// Asked all the time it takes, here and after a restart.
    async fn may_go_on(&mut self, stored: &StoredSession, turn: &Turn) -> Result<bool> {
        let writer = stored.writer(&turn.by);
        if !stored.is_shared() && writer == stored.user() {
            return Ok(true);
        }
        match self.rules.check_writer(writer, stored).await {
            Ok(()) => Ok(true),
            Err(error) if is_refusal(&error) => {
                tracing::info!(session = self.chat().id(), %error, "ended a turn of somebody who lost their access");
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Take over what became of the runs of the session. True when something
    /// did. Neither a run that cannot be looked at now nor one that keeps being
    /// reported as it is known holds up anything else.
    async fn look_at_runs(&mut self, stored: &StoredSession) -> Result<bool> {
        if !stored.has_open_runs() {
            return Ok(false);
        }
        let mut has_changed = false;
        for run in stored.runs.iter().filter(|run| !run.is_over) {
            match self.backend.look_at_run(run).await {
                Ok(Some(report)) => {
                    self.chat().follow_run(&run.run_id, &report).await?;
                    has_changed |= report.mark != run.mark;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(session = self.chat().id(), run = run.run_id, %error, "could not look at a run");
                }
            }
        }
        Ok(has_changed)
    }

    /// End an agent that no follower holds. The machine may be connected to
    /// another process, which then does this.
    async fn end_agent(&mut self, stored: &StoredSession) -> Result<Next> {
        let place = &stored.work.place;
        let rest = self.backend.end(&stored.session, place).await?;
        let next = if rest.is_none() { Next::Look } else { Next::Leave };
        self.chat().ended(place, rest).await?;
        Ok(next)
    }

    /// Go on with a turn that an earlier follower left.
    async fn take_up(&mut self, stored: &StoredSession, turn: &Turn) -> Result<Next> {
        let writer = stored.writer(&turn.by);
        self.writer = writer.map(str::to_owned);
        // An agent that has to stop is told so if it can be reached: by another
        // process perhaps, or here once its machine is back from a restart.
        // Later the turn ends without, and the agent when it can be reached.
        let over_for = turn.interrupted.and_then(|since| (Utc::now() - since).to_std().ok());
        let is_over = over_for.is_some_and(|time| time >= CANCEL_GRACE);
        match self.backend.admit(&stored.session, writer, Utc::now(), TurnKind::Running).await {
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
                let place = &stored.work.place;
                let link = match self.backend.resume(&stored.session, place, connection, &turn.entry).await {
                    Err(error) if !is_over => return Err(error),
                    link => link.ok().flatten(),
                };
                link.map(|link| Live { link, number: connection.number, seen: connection.last_frame })
            }
            None => None,
        };
        self.live = resumed;
        self.threads = stored.work.threads.clone();
        let knows_messages = self.live.as_ref().is_some_and(|live| live.link.knows_messages());
        if !turn.is_sent && knows_messages && !is_over {
            self.say(stored, writer, &turn.entry, turn.run.as_deref()).await?;
        } else if !turn.is_sent {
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
        let writer = stored.writer(&next.by);
        // It may have waited for days.
        match self.rules.check_writer(writer, stored).await {
            Ok(()) => {}
            Err(error) if is_refusal(&error) => {
                if writer != stored.user() {
                    let why = self.unsent(next, "they may not use this chat any more").await?;
                    self.chat().give_up(&next.entry, why).await?;
                    return Ok(Next::Look);
                }
                return self.hold(stored, next, SessionState::Failed, format!("{DENIED}: {error}")).await;
            }
            // Not known now: the message waits.
            Err(error) => return Err(error),
        }
        let kind = if next.run.is_some() { TurnKind::Result } else { TurnKind::Message };
        match self.backend.admit(&stored.session, writer, next.at, kind).await {
            Ok(Admission::Granted(slot)) => self.slot = Some(slot),
            Ok(Admission::Queued) => return Ok(Next::Listen),
            Ok(Admission::Unreachable) => return Ok(Next::Leave),
            Ok(Admission::OutOfQuota(why)) => {
                return self.hold(stored, next, SessionState::OutOfQuota, why).await;
            }
            Err(error) if error.is_transient() => return Err(error),
            Err(error) => return self.hold(stored, next, SessionState::Failed, shown(&error)).await,
        }
        self.store().await?;
        if let Err(error) = self.prepare(stored).await? {
            self.hang_up().await;
            self.free_slot().await;
            if error.is_transient() && Utc::now() - next.at < START_WITHIN {
                return Err(error);
            }
            return self.hold(stored, next, SessionState::Failed, shown(&error)).await;
        }
        let Some(place) = self.live.as_ref().map(|live| live.link.place()) else { return Ok(Next::Look) };
        if !self.chat().begin_turn(&next.entry, &place).await? {
            self.free_slot().await;
            return Ok(Next::Look);
        }
        self.threads = Threads::default();
        self.writer = writer.map(str::to_owned);
        self.say(stored, writer, &next.entry, next.run.as_deref()).await?;
        Ok(Next::Look)
    }

    /// The first message cannot be sent now. It waits until somebody writes
    /// again, as `state` says, unless it would hold up what others wrote.
    async fn hold(&mut self, stored: &StoredSession, next: &Queued, state: SessionState, why: String) -> Result<Next> {
        if stored.holds_up_others(stored.writer(&next.by)) {
            let why = self.unsent(next, &why).await?;
            self.chat().give_up(&next.entry, why).await?;
            return Ok(Next::Look);
        }
        let level = match state {
            SessionState::OutOfQuota => NoticeLevel::Warning,
            _ => NoticeLevel::Error,
        };
        self.chat().hold(state, level, why).await?;
        Ok(Next::Look)
    }

    /// What people read about a message that was given up.
    async fn unsent(&mut self, next: &Queued, why: &str) -> Result<String> {
        Ok(match self.chat().entry(&next.entry).await?.kind {
            EntryKind::User { author: Some(author), .. } => {
                format!("The message of {} was not sent: {why}", author.name)
            }
            EntryKind::User { .. } => format!("A message was not sent: {why}"),
            _ => format!("The assistant does not tell what came of the work: {why}"),
        })
    }

    /// Give the agent the message `entry` of `user`.
    async fn say(&mut self, stored: &StoredSession, user: Option<&str>, entry: &str, run: Option<&str>) -> Result<()> {
        let text = self.chat().whole_text(entry).await?;
        let owner = stored.owner_person();
        let author = match self.chat().entry(entry).await?.kind {
            EntryKind::User { author, .. } => author.or_else(|| owner.clone()),
            _ => None,
        };
        let Some(live) = &mut self.live else { return Ok(()) };
        let (author, owner, has_guests) = (author.as_ref(), owner.as_ref(), stored.has_guests);
        match live.link.prompt(&Message { entry, text: &text, user, author, owner, has_guests, run }).await {
            Ok(()) => self.chat().sent(entry).await,
            Err(error) => self.cut(SessionState::Failed, Some((NoticeLevel::Error, &shown(&error))), true).await,
        }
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
        let (Some(live), Some(agent)) = (&mut self.live, &stored.session.agent) else { return Ok(Ok(())) };
        Ok(live.link.configure(agent).await)
    }

    /// Give the agent the answers it waits for. In a turn that is to end,
    /// questions without one are called off, as the protocol asks for. Another
    /// message of who was asked is no answer, but says that none will come.
    async fn pass_answers(&mut self, stored: &StoredSession, call_off: bool) -> Result<()> {
        for ask in &stored.work.asks {
            let call_off = call_off || (ask.is_question && stored.gives_no_answer());
            let Some(answer) = self.chat().answer_to(ask, call_off).await? else { continue };
            let Some(live) = &mut self.live else { return Ok(()) };
            match live.link.answer(&ask.request, answer.as_ref()).await {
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

/// Somebody may not do something, as opposed to: that is not known now.
fn is_refusal(error: &Error) -> bool {
    matches!(error, Error::NotFound(_) | Error::Forbidden(_) | Error::Invalid(_))
}

/// An internal error is for the log, not for the transcript.
fn shown(error: &Error) -> String {
    if let Error::Internal(cause) = error {
        tracing::error!(%cause, "an agent could not work for a chat session");
        return "The agent could not be started: carrier had an internal error.".into();
    }
    error.to_string()
}

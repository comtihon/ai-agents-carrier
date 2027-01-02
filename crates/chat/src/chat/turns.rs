//! Messages and turns: what a person sent, whether the agent got it, and how a
//! turn begins and ends.
//!
//! Every step can be repeated after the process died in it. The session is
//! written last, and with it goes what makes the step count as done.

use super::*;
use crate::changes::{Change, ToolUpdate};
use crate::edit;
use crate::entry::{Delivery, NoticeLevel, ToolStatus};
use crate::session::{title_of, Ask, Queued, Threads, Turn, EVERYBODY};

/// Messages that may wait for the agent.
const MAX_QUEUE: usize = 20;

/// How a turn ended.
#[derive(Debug, Clone)]
pub(crate) struct TurnEnd {
    pub state: SessionState,
    pub notice: Option<(NoticeLevel, String)>,
    /// The agent did not get the message, as far as is known.
    pub is_undelivered: bool,
    /// The agent may still be at it.
    pub must_end: bool,
}

/// Who writes in a session; `None` without authentication.
#[derive(Debug, Clone)]
pub(crate) struct Writer(pub Option<Person>);

impl Writer {
    fn id(&self) -> Option<&str> {
        self.0.as_ref().map(|person| person.id.as_str())
    }

    /// As the sender of an operation.
    fn author(&self) -> Author {
        Author::User(self.id().unwrap_or(EVERYBODY).to_owned())
    }

    fn says(&self, text: String, delivery: Delivery) -> EntryKind {
        EntryKind::User { text, attachments: Vec::new(), delivery, author: self.0.clone() }
    }
}

fn notice((level, text): (NoticeLevel, String)) -> EntryKind {
    EntryKind::Notice { level, text }
}

impl Chat {
    /// Add a message for the agent: behind the others, or with `now` before
    /// them and instead of the turn that is going on.
    pub(crate) async fn queue(&self, by: &Writer, op: &OpId, text: String, now: bool) -> Result<Entry> {
        let _writing = self.writing.lock().await;
        let stored = self.stored().await?;
        if stored.is_closed() {
            return Err(Error::Conflict("this session is closed".into()));
        }
        if stored.work.queue.len() >= MAX_QUEUE {
            return Err(Error::Conflict(format!("{MAX_QUEUE} messages are waiting already")));
        }
        let title = title_of(&text);
        let entry =
            self.insert(stored.last_page, Origin::Operation(&by.author(), op), by.says(text, Delivery::Queued)).await?;
        let is_new = matches!(entry.kind, EntryKind::User { delivery: Delivery::Queued, .. });
        self.settle(std::slice::from_ref(&entry), None, |_, stored| {
            let work = &stored.work;
            let is_known = work.queue.iter().any(|queued| queued.entry == entry.id)
                || work.turn.as_ref().is_some_and(|turn| turn.entry == entry.id);
            if !is_new || is_known {
                return;
            }
            let at = if now { 0 } else { work.queue.len() };
            stored.has_messages = true;
            stored.has_guests |= by.id() != stored.user();
            if stored.session.title.is_empty() {
                stored.session.title.clone_from(&title);
            }
            let work = &mut stored.work;
            let writer = by.id().map(str::to_owned);
            work.queue.insert(at, Queued { entry: entry.id.clone(), at: entry.at, run: None, by: writer });
            if let Some(turn) = work.turn.as_mut().filter(|_| now) {
                turn.interrupted.get_or_insert_with(edit::now);
            }
            if matches!(stored.session.state, SessionState::Failed | SessionState::OutOfQuota) {
                stored.session.state = SessionState::Idle;
            }
        })
        .await?;
        Ok(entry)
    }

    /// Add what is for the other people only. Nothing else comes of it: it is
    /// in no queue and no title, which is where an agent gets its texts from.
    pub(crate) async fn note(&self, by: &Writer, op: &OpId, text: String) -> Result<Entry> {
        let _writing = self.writing.lock().await;
        let stored = self.stored().await?;
        if stored.is_closed() {
            return Err(Error::Conflict("this session is closed".into()));
        }
        let origin = Origin::Operation(&by.author(), op);
        let entry = self.insert(stored.last_page, origin, by.says(text, Delivery::Note)).await?;
        self.settle(std::slice::from_ref(&entry), None, |_, stored| {
            stored.has_messages = true;
            stored.session.updated_at = entry.at;
        })
        .await?;
        Ok(entry)
    }

    /// Give up the message `entry` that waits, and say why: the messages of
    /// others behind it must not wait for its author.
    pub(crate) async fn give_up(&self, entry: &str, why: String) -> Result<()> {
        let _writing = self.writing.lock().await;
        self.deliver(entry, Delivery::Failed).await?;
        let notice = self.remark(NoticeLevel::Warning, why).await?;
        self.settle(&[notice], None, |_, stored| stored.work.queue.retain(|queued| queued.entry != entry)).await
    }

    /// Ask for the end of the turn; the follower sees to it.
    pub(crate) async fn interrupt(&self) -> Result<()> {
        let _writing = self.writing.lock().await;
        let mark = |stored: &mut StoredSession| {
            if let Some(turn) = &mut stored.work.turn {
                turn.interrupted.get_or_insert_with(edit::now);
            }
            Ok(())
        };
        self.edit_session(mark).await.map(drop)
    }

    /// Nothing more is sent to the agent. What it wrote stays readable.
    pub(crate) async fn close(&self) -> Result<()> {
        let _writing = self.writing.lock().await;
        let close = |stored: &mut StoredSession| {
            stored.session.state = SessionState::Closed;
            stored.work.must_end = !stored.work.place.is_null();
            Ok(())
        };
        let stored = self.edit_session(close).await?;
        for queued in &stored.work.queue {
            self.deliver(&queued.entry, Delivery::Failed).await?;
        }
        for ask in stored.runs.iter().flat_map(|run| &run.asks) {
            self.change(&ask.entry, call_off_question).await?;
        }
        let clear = |stored: &mut StoredSession| {
            stored.work.queue.clear();
            let asks = stored.runs.iter().flat_map(|run| &run.asks);
            stored.session.open_entries.retain(|open| asks.clone().all(|ask| ask.entry != *open));
            Ok(())
        };
        self.edit_session(clear).await.map(drop)
    }

    /// Take `entry` from the queue: from now on a turn is open, also for a
    /// process that takes over. False when the queue changed meanwhile.
    pub(crate) async fn begin_turn(&self, entry: &str, place: &Value) -> Result<bool> {
        let _writing = self.writing.lock().await;
        // What the agent said between two turns ends here.
        self.finish(&self.stored().await?.work.threads).await?;
        let mut begun = false;
        self.edit_session(|stored| {
            begun = stored.wants_turn() && stored.work.queue.first().is_some_and(|next| next.entry == entry);
            if begun {
                let work = &mut stored.work;
                let Queued { run, by, .. } = work.queue.remove(0);
                work.turn = Some(Turn { entry: entry.to_owned(), run, by, is_sent: false, interrupted: None });
                work.turns += 1;
                work.threads = Threads::default();
                work.place.clone_from(place);
                stored.session.state = SessionState::Working;
            }
            Ok(())
        })
        .await?;
        Ok(begun)
    }

    /// The agent has the message of the turn.
    pub(crate) async fn sent(&self, entry: &str) -> Result<()> {
        let _writing = self.writing.lock().await;
        self.deliver(entry, Delivery::Sent).await?;
        let mark = |stored: &mut StoredSession| {
            if let Some(turn) = &mut stored.work.turn {
                turn.is_sent = true;
            }
            Ok(())
        };
        self.edit_session(mark).await.map(drop)
    }

    /// The answer the agent waits for, once there is one; `Some(None)` when the
    /// question was called off. `call_off`: do that now if nobody answered.
    pub(crate) async fn answer_to(&self, ask: &Ask, call_off: bool) -> Result<Option<Option<Answer>>> {
        let _writing = self.writing.lock().await;
        if call_off {
            self.change(&ask.entry, call_off_question).await?;
        }
        Ok(match self.transcript.entry(&ask.entry).await?.kind {
            EntryKind::Permission { answer: Some(answer), answered_by, .. } => {
                Some(answered_by.map(|_| Answer::Permission { answer }))
            }
            EntryKind::Question { answers: Some(answers), .. } => {
                Some((!answers.is_empty()).then_some(Answer::Question { answers }))
            }
            _ => None,
        })
    }

    /// The agent has the answer.
    pub(crate) async fn passed_on(&self, entry: &str) -> Result<()> {
        let _writing = self.writing.lock().await;
        let stored = self
            .edit_session(|stored| {
                stored.work.asks.retain(|ask| ask.entry != entry);
                stored.session.open_entries.retain(|open| open != entry);
                Ok(())
            })
            .await?;
        if stored.session.open_entries.is_empty() {
            self.plan_goes_on(stored.last_page).await?;
        }
        // Another process may have taken the answer, unseen by readers here.
        self.telling(async {
            self.log.publish(Event::Entry(self.transcript.entry(entry).await?));
            Ok(())
        })
        .await
    }

    /// End the turn and everything that was open in it. `received`: the frame
    /// that said so, with its connection.
    pub(crate) async fn end_turn(&self, end: &TurnEnd, received: Option<(u32, u64)>) -> Result<()> {
        let _writing = self.writing.lock().await;
        let stored = self.stored().await?;
        let Some(turn) = &stored.work.turn else { return Ok(()) };
        self.finish(&stored.work.threads).await?;
        for ask in &stored.work.asks {
            self.change(&ask.entry, call_off_question).await?;
        }
        self.deliver(&turn.entry, if end.is_undelivered { Delivery::Failed } else { Delivery::Sent }).await?;
        let mut inserted = Vec::new();
        if let Some(said) = end.notice.clone() {
            // The number makes a repeat of this find the notice.
            let op = OpId::parse(&format!("turn-{}-end", stored.work.turns))?;
            inserted.push(self.insert(stored.last_page, Origin::Operation(&Author::Carrier, &op), notice(said)).await?);
        }
        if !stored.session.open_entries.is_empty() {
            self.plan_goes_on(stored.last_page).await?;
        }
        self.settle(&inserted, received, |_, stored| {
            // What a run asks stays open.
            let asks = stored.runs.iter().flat_map(|run| &run.asks);
            stored.session.open_entries.retain(|open| asks.clone().any(|ask| ask.entry == *open));
            let writer = stored.work.turn.as_ref().and_then(|turn| stored.writer(&turn.by));
            let holds_up_others = stored.holds_up_others(writer);
            let work = &mut stored.work;
            (work.turn, work.asks, work.threads) = (None, Vec::new(), Threads::default());
            work.must_end |= end.must_end;
            if !stored.is_closed() {
                let is_stuck = matches!(end.state, SessionState::Failed | SessionState::OutOfQuota);
                // Nobody has to write again because of what became of another
                // one's message.
                stored.session.state = if is_stuck && holds_up_others { SessionState::Idle } else { end.state };
            }
        })
        .await
    }

    /// What [`crate::AgentBackend::end`] said about the agent at `place`.
    pub(crate) async fn ended(&self, place: &Value, rest: Option<Value>) -> Result<()> {
        let _writing = self.writing.lock().await;
        self.edit_session(|stored| {
            let is_closed = stored.is_closed();
            let work = &mut stored.work;
            if work.place != *place {
                return Ok(());
            }
            work.must_end = rest.is_some();
            match &rest {
                Some(rest) => work.place.clone_from(rest),
                None if is_closed => work.place = Value::Null,
                // The next agent goes on from there.
                None => {}
            }
            Ok(())
        })
        .await
        .map(drop)
    }

    /// Keep the queue as it is until the person writes again, and say why.
    pub(crate) async fn hold(&self, state: SessionState, level: NoticeLevel, why: String) -> Result<()> {
        let _writing = self.writing.lock().await;
        let entry = self.remark(level, why).await?;
        self.settle(&[entry], None, |_, stored| {
            if !stored.is_closed() {
                stored.session.state = state;
            }
        })
        .await
    }

    pub(crate) async fn remember(&self, level: NoticeLevel, text: String) -> Result<()> {
        let _writing = self.writing.lock().await;
        let entry = self.remark(level, text).await?;
        self.settle(&[entry], None, |_, _| {}).await
    }

    async fn remark(&self, level: NoticeLevel, text: String) -> Result<Entry> {
        let op = OpId::parse(&Uuid::new_v4().simple().to_string())?;
        let hint = self.stored().await?.last_page;
        self.insert(hint, Origin::Operation(&Author::Carrier, &op), notice((level, text))).await
    }

    /// The agent says no more to what it left open.
    async fn finish(&self, threads: &Threads) -> Result<()> {
        if let Some(text) = &threads.text {
            self.change(&text.entry, |kind| Change::Finish.apply(kind)).await?;
        }
        let broken_off = Change::Tool(ToolUpdate { status: Some(ToolStatus::Failed), ..ToolUpdate::default() });
        for tool in threads.tools.iter().filter(|tool| tool.is_running) {
            self.change(&tool.entry, |kind| broken_off.apply(kind)).await?;
        }
        Ok(())
    }

    async fn deliver(&self, entry: &str, state: Delivery) -> Result<()> {
        self.change(entry, |kind| {
            if let EntryKind::User { delivery, .. } = kind {
                *delivery = state;
            }
            Ok(())
        })
        .await
    }

    pub(super) async fn change(
        &self,
        entry: &str,
        change: impl FnMut(&mut EntryKind) -> Result<()> + Send,
    ) -> Result<()> {
        self.telling(async {
            if let Some(changed) = self.transcript.change(entry, change).await? {
                self.log.publish(entry_changed(&changed.before, changed.after));
            }
            Ok(())
        })
        .await
    }

    async fn plan_goes_on(&self, last_page: u64) -> Result<()> {
        let pos = self.transcript.last_pos(last_page).await?;
        let occasion = Occasion { by: Author::Carrier, at: now(), pos };
        self.edit_plan(|plan| {
            plan.answered(&occasion);
            Ok(())
        })
        .await
        .map(drop)
    }
}

/// `answered_by` stays empty: nobody chose.
pub(super) fn call_off_question(kind: &mut EntryKind) -> Result<()> {
    match kind {
        EntryKind::Permission { answer: answer @ None, .. } => *answer = Some("cancelled".into()),
        EntryKind::Question { answers: answers @ None, .. } => *answers = Some(Vec::new()),
        _ => {}
    }
    Ok(())
}

//! One session's connection to the assistant. The turn runs in a task of its
//! own, which ends with the link.

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;

use async_trait::async_trait;
use carrier_chat::{
    AgentChoice, AgentLink, Answer, Connection, End, Message, NoticeLevel, Numbered, ToolStatus, ToolUpdate, Update,
};
use carrier_core::{Error, Result, Value};
use carrier_net::mask::masker;
use futures::FutureExt;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::task::JoinHandle;

use super::teller::{name_of, request_of, Teller};
use super::{masked, place, Assistant};
use crate::plugins::chat::authors::From;
use crate::plugins::chat::meter::Standing;
use crate::plugins::chat::thread::{Progress, Thread, INTERRUPTED};
use crate::plugins::chat::tools::ASK_USER;
use crate::plugins::chat::turn::Turn;

/// An answer that ends carrier itself must not do so for ever.
const MAX_RESTARTS: u32 = 5;

const MAX_RACES: usize = 3;

const RESTARTED: &str = "Carrier was interrupted while it worked on this answer, and goes on with it now.";
const GIVEN_UP: &str = "This answer was interrupted again and again, so carrier gave it up. Write again to go on.";
const LOST: &str = "The conversation of this chat is gone, and with it the rest of this answer. Write again to go on.";

pub struct Link {
    assistant: Assistant,
    session: String,
    connection: String,
    received: u64,
    teller: Teller,
    updates: UnboundedReceiver<Numbered>,
    turn: Option<JoinHandle<()>>,
    /// The message this went on with.
    resumed: Option<String>,
    /// There is nothing to go on with, unless a message is sent now.
    is_lost: bool,
}

impl Drop for Link {
    fn drop(&mut self) {
        if let Some(turn) = self.turn.take() {
            turn.abort();
        }
    }
}

impl Link {
    pub fn new(assistant: Assistant, session: String, connection: String, received: u64) -> Self {
        let (sender, updates) = unbounded_channel();
        let teller = Teller::new(sender, received);
        Self { assistant, session, connection, received, teller, updates, turn: None, resumed: None, is_lost: false }
    }

    /// Go on with the answer to the message `entry`, if that one arrived.
    pub async fn resume(assistant: Assistant, session: &str, connection: &Connection, entry: &str) -> Result<Self> {
        let thread = assistant.threads.of_session(session).await?;
        let mut link = Self::new(assistant, session.to_owned(), connection.id.clone(), connection.last_frame);
        let is_its = |progress: &Progress| progress.entry == entry && progress.connection == connection.id;
        let Some(mut thread) = thread.filter(|thread| thread.progress.as_ref().is_some_and(is_its)) else {
            link.teller.repeat(Vec::new(), connection.last_frame);
            link.is_lost = true;
            return Ok(link);
        };
        let Some(progress) = thread.progress.as_mut() else { return Ok(link) };
        let is_new = |update: &Numbered| update.frame > connection.last_frame;
        let journal = progress.journal.iter().filter(|update| is_new(update)).cloned().collect();
        link.resumed = Some(entry.to_owned());
        link.teller.open();
        link.teller.repeat(journal, progress.last);
        if progress.is_over || thread.is_answered() {
            link.teller.end(End::Done);
        } else if thread.asked.is_empty() {
            link.go_on_after_restart(thread).await?;
        }
        Ok(link)
    }

    async fn go_on_after_restart(&mut self, mut thread: Thread) -> Result<()> {
        let restarts = thread.progress.as_mut().map_or(0, |progress| {
            progress.restarts += 1;
            progress.restarts
        });
        if restarts > MAX_RESTARTS {
            self.teller.end(End::Failed(GIVEN_UP.into()));
            return Ok(());
        }
        let Some(turn) = self.prepare(&thread).await? else { return Ok(()) };
        // What they did is not known, so the model is told, and no call is
        // repeated here.
        for call in thread.close_open_calls().iter().filter(|call| call.name != ASK_USER) {
            let (status, output) = (Some(ToolStatus::Failed), Some(INTERRUPTED.to_owned()));
            let change = ToolUpdate { status, output, ..ToolUpdate::default() };
            self.teller.tell(Update::Tool { call: name_of(&thread, call), change });
        }
        self.teller.tell(Update::Notice { level: NoticeLevel::Info, text: RESTARTED.into() });
        turn.save(&mut thread).await?;
        let was_near = nearest(&turn).await.is_some();
        self.start(turn, thread, was_near);
        Ok(())
    }

    /// A turn for whoever wrote the message that `thread` answers. `None` when
    /// they may not chat any more; then the turn is over.
    async fn prepare(&self, thread: &Thread) -> Result<Option<Turn<Teller>>> {
        let progress = thread.progress.as_ref();
        let (user, run) = (progress.and_then(|p| p.user.as_deref()), progress.and_then(|p| p.run.as_deref()));
        match self.assistant.turn(&self.session, user, run, self.teller.clone()).await {
            Ok(turn) => Ok(Some(turn)),
            Err(error @ (Error::Forbidden(_) | Error::NotFound(_))) => {
                self.teller.end(ending(error));
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Store the message, as the one that is answered now.
    async fn take(&self, turn: &Turn<Teller>, message: &Message<'_>) -> Result<Thread> {
        let mut thread = match self.thread().await? {
            Some(thread) => thread,
            None => self.assistant.threads.begin_session(&self.session).await?,
        };
        let (from, text) = match message.run {
            Some(run) => (From::Carrier, self.assistant.follow.ended(run, message.text).await?),
            None => (From::person(message.author), message.text.to_owned()),
        };
        thread.say_from(from, message.owner, text);
        thread.progress = Some(Progress {
            entry: message.entry.to_owned(),
            user: message.user.map(str::to_owned),
            run: message.run.map(str::to_owned),
            connection: self.connection.clone(),
            ..Progress::default()
        });
        turn.save(&mut thread).await?;
        Ok(thread)
    }

    /// `was_near`: somebody was told of a cap already.
    fn start(&mut self, turn: Turn<Teller>, mut thread: Thread, was_near: bool) {
        let teller = self.teller.clone();
        self.turn = Some(tokio::spawn(async move {
            let work = async {
                turn.go_on(&mut thread).await?;
                if thread.asked.is_empty() {
                    warn(&turn, was_near).await;
                }
                Ok(thread.asked.is_empty())
            };
            let worked = AssertUnwindSafe(work).catch_unwind().await;
            match worked.unwrap_or_else(|_| Err(Error::internal("an answer in the chat panicked"))) {
                Ok(true) => teller.end(End::Done),
                // The questions are told, and the session waits with them.
                Ok(false) => {}
                Err(error) => teller.end(ending(error)),
            }
        }));
    }

    /// A tool that runs already goes on to its end, see [`Turn::go_on`].
    async fn stop(&mut self) {
        if let Some(turn) = self.turn.take() {
            turn.abort();
            // Else it might still tell something in the next one.
            let _ = turn.await;
        }
    }

    /// Begin the answer to `message`.
    async fn begin(&mut self, message: &Message<'_>) -> Result<()> {
        self.stop().await;
        let turn = self.assistant.turn(&self.session, message.user, message.run, self.teller.clone()).await?;
        let mut races = 0;
        let thread = loop {
            match self.take(&turn, message).await {
                // The turn that was stopped was storing something.
                Err(Error::Conflict(_)) if races < MAX_RACES => races += 1,
                taken => break taken?,
            }
        };
        self.is_lost = false;
        // Before this message counts.
        let was_near = nearest(&turn).await.is_some();
        if message.run.is_none() {
            if let Err(error) = turn.meter.message(turn.caller().subject()).await {
                tracing::error!(%error, "a message in the chat is not counted");
            }
        }
        self.teller.open();
        self.start(turn, thread, was_near);
        Ok(())
    }

    async fn thread(&self) -> Result<Option<Thread>> {
        self.assistant.threads.of_session(&self.session).await
    }
}

/// How an answer ends that failed.
fn ending(error: Error) -> End {
    match error {
        Error::Internal(cause) => {
            tracing::error!(%cause, "an answer in the chat failed");
            End::Failed("Carrier had an internal error.".into())
        }
        Error::Exhausted(why) => End::OutOfQuota(masker().mask_text(&why)),
        error => End::Failed(masker().mask_text(&error.to_string())),
    }
}

/// The cap that is nearest to its end, if that is near.
async fn nearest(turn: &Turn<Teller>) -> Option<Standing> {
    let standings = turn.standings().await.unwrap_or_else(|error| {
        tracing::warn!(%error, "the limits of the chat could not be read");
        Vec::new()
    });
    standings.into_iter().filter(Standing::is_near).max_by(|a, b| a.part.total_cmp(&b.part))
}

/// Say so when a cap came near its end with this answer. With every answer it
/// would fill the transcript.
async fn warn(turn: &Turn<Teller>, was_near: bool) {
    if let (false, Some(near)) = (was_near, nearest(turn).await) {
        turn.listener.tell(Update::Notice { level: NoticeLevel::Warning, text: near.warning() });
    }
}

#[async_trait]
impl AgentLink for Link {
    fn connection(&self) -> (String, u64) {
        (self.connection.clone(), self.received)
    }

    fn place(&self) -> Value {
        place()
    }

    async fn configure(&mut self, _: &AgentChoice) -> Result<()> {
        Ok(())
    }

    async fn prompt(&mut self, message: &Message<'_>) -> Result<()> {
        if self.resumed.as_deref() == Some(message.entry) {
            return Ok(());
        }
        self.begin(message).await.map_err(masked)
    }

    fn knows_messages(&self) -> bool {
        true
    }

    async fn interrupt(&mut self) -> Result<()> {
        self.stop().await;
        self.teller.end(End::Cancelled);
        Ok(())
    }

    async fn answer(&mut self, request: &Value, answer: Option<&Answer>) -> Result<()> {
        // Another question, or none: this one was answered before.
        let waiting = |thread: &Thread| !thread.asked.is_empty() && request_of(thread) == *request;
        let Some(mut thread) = self.thread().await?.filter(waiting) else { return Ok(()) };
        let Some(turn) = self.prepare(&thread).await? else { return Ok(()) };
        match answer {
            Some(Answer::Question { answers }) => {
                let numbered = answers.iter().enumerate().map(|(number, answer)| (number.to_string(), answer.clone()));
                thread.resume(&numbered.collect::<BTreeMap<_, _>>());
                turn.save(&mut thread).await?;
                let was_near = nearest(&turn).await.is_some();
                self.start(turn, thread, was_near);
            }
            Some(Answer::Permission { .. }) => {
                return Err(Error::Invalid("the assistant asked no permission".into()));
            }
            None => {
                if let Some(progress) = &mut thread.progress {
                    progress.is_over = true;
                }
                turn.save(&mut thread).await?;
                self.teller.end(End::Done);
            }
        }
        Ok(())
    }

    async fn next(&mut self) -> Option<Numbered> {
        if std::mem::take(&mut self.is_lost) {
            self.teller.open();
            self.teller.end(End::Failed(LOST.into()));
        }
        self.updates.recv().await
    }

    fn stored(&mut self, frame: u64) {
        self.teller.forget(frame);
    }

    async fn close(self: Box<Self>) {}
}

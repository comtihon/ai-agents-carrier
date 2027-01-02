//! What the agent says, on its way into the transcript.

use super::*;
use crate::changes::{Change, Frame, ToolUpdate};
use crate::entry::{EntryKind, ToolCall, ToolKind, ToolStatus};
use crate::event::Event;
use crate::session::{Ask, OpenText, OpenTool};

/// What an inserted entry means for later updates.
enum Role {
    Text {
        is_thought: bool,
    },
    Tool {
        call: String,
        is_running: bool,
    },
    Ask(Ask),
    /// Of the workflow with this id.
    Draft(String),
    Notice,
}

impl Follower {
    /// Store what the agent says until the session has to be looked at.
    pub(super) async fn listen(&mut self, look_in: Duration) -> Result<()> {
        let look_at = Instant::now() + look_in;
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
                (kind, Role::Ask(Ask { entry: String::new(), request, is_question: false }))
            }
            Update::Question { request, questions } => {
                let kind = EntryKind::Question { questions, answers: None };
                (kind, Role::Ask(Ask { entry: String::new(), request, is_question: true }))
            }
            Update::Draft { workflow_id, data } => {
                self.take(Frame { number: frame, ..Frame::default() });
                self.store_with(Role::Draft(workflow_id)).await?;
                self.chat().log().publish(Event::Draft(data));
                return Ok(false);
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

    pub(super) async fn store(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        self.store_with(Role::Notice).await
    }

    async fn store_with(&mut self, role: Role) -> Result<()> {
        self.store_at = None;
        let batch = std::mem::take(&mut self.batch);
        let Some((number, last)) = self.live.as_ref().map(|live| (live.number, live.seen)) else { return Ok(()) };
        let threads = &self.threads;
        let inserted = self
            .chat()
            .apply_and(number, &batch, |inserted, stored| {
                let work = &mut stored.work;
                work.threads.clone_from(threads);
                if let Role::Draft(workflow) = &role {
                    let drafts = &mut stored.session.drafts;
                    drafts.retain(|known| known != workflow);
                    drafts.push(workflow.clone());
                }
                let Some(entry) = inserted.last() else { return };
                role.take(&mut work.threads, &entry.id);
                if let Role::Ask(ask) = &role {
                    if !work.asks.iter().any(|ask| ask.entry == entry.id) {
                        work.asks.push(Ask { entry: entry.id.clone(), ..ask.clone() });
                    }
                }
            })
            .await?;
        if let Some(entry) = inserted.last() {
            role.take(&mut self.threads, &entry.id);
        }
        if let Some(live) = &mut self.live {
            live.link.stored(last);
        }
        Ok(())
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
            Self::Ask(_) | Self::Draft(_) | Self::Notice => {}
        }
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

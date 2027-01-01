//! A connection together with what its events mean for the step.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::{json, Value};
use chrono::Utc;
use tokio::sync::watch;
use tokio::time::Instant;

use super::connection::{AcpError, Arrived, Connection, Event, Events, Reply};
use super::files::FileLog;
use super::permission::PermissionPolicy;
use super::transport::{Dial, DialError, Resumption};
use super::turn::Turn;
use crate::inbox::Inbox;
use crate::limits::meters::{Meters, QuotaMeter};
use crate::progress::Notes;

/// How long an agent may take to end a turn it was asked to end.
const CANCEL_GRACE: Duration = Duration::from_secs(60);

/// What the agent's events change.
pub(super) struct View {
    pub notes: Notes,
    pub turn: Turn,
    pub files: FileLog,
    pub permissions: PermissionPolicy,
    /// The session is being taken up again. `session/load` replays the
    /// conversation: its updates are history. `session/resume` sends none.
    pub loading: bool,
    /// What the agent says about its account's quota.
    pub meters: Meters,
    pub quota: watch::Sender<Option<Vec<QuotaMeter>>>,
    /// The agent asked a person this.
    pub question: Option<String>,
}

fn question(params: &Value) -> String {
    let text = params["question"].as_str().unwrap_or_default().trim();
    let options: Vec<&str> = params["options"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if options.is_empty() {
        text.to_owned()
    } else {
        format!("{text}\nOptions: {}", options.join(", "))
    }
}

impl View {
    fn tell_quota(&self) {
        self.quota.send_replace(Some(self.meters.list()));
    }

    async fn see(&mut self, event: Event, connection: &Connection) {
        match event {
            Event::Notification { method, params } => match method.as_str() {
                "session/update" if !self.loading => {
                    let update = &params["update"];
                    let limit = &update["_meta"]["_claude/rateLimit"];
                    if limit.is_object() {
                        self.meters.claude_event(limit, Utc::now());
                        self.tell_quota();
                    }
                    self.turn.update(update, &self.notes).await;
                }
                "quota/status_update" => {
                    self.meters.snapshot(&params, Utc::now());
                    self.tell_quota();
                }
                "_proxy/agent_exited" => self.notes.add(format!("agent exited (code {})", params["code"])).await,
                "_proxy/workspace" => {
                    if let Some(error) = self.files.follow(&params) {
                        self.notes.add(format!("workspace upload failed: {error}")).await;
                    }
                }
                _ => {}
            },
            Event::Request { id, method, params } => match method.as_str() {
                "session/request_permission" => {
                    let (answer, refused) = self.permissions.answer(&params);
                    if let Some(title) = refused {
                        self.notes.add(format!("permission refused: {}", crate::text::clip(&title, 200))).await;
                    }
                    connection.respond(id, Ok(answer));
                }
                "_carrier/ask" => {
                    // Nobody waits in a turn for a person: the session ends
                    // here and goes on with the answer.
                    self.question.get_or_insert(question(&params));
                    connection.respond(id, Ok(json!({ "cancelled": true })));
                }
                other => connection.respond(id, Err(AcpError::unknown_method(other))),
            },
            // Requests are not followed here.
            Event::Answer { .. } => {}
        }
    }
}

pub(super) struct Link {
    pub connection: Connection,
    events: Events,
}

impl Link {
    pub async fn open(dial: Arc<dyn Dial>, from: Option<Resumption>, first_id: i64) -> Result<Self, DialError> {
        let (connection, events) = Connection::open(dial, from, first_id).await?;
        Ok(Self { connection, events })
    }

    /// The connection and what arrives over it, for a reader of its own.
    pub fn into_parts(self) -> (Connection, Events) {
        (self.connection, self.events)
    }

    /// End the agent process and the connection. What the agent still says is
    /// of no interest, and must not hold up the answer.
    pub async fn shut_down(self) {
        drop(self.events);
        self.connection.shut_down().await;
    }

    /// The answer behind `reply`, after everything the agent sent before it.
    async fn answer(&mut self, reply: Reply, view: &mut View) -> Result<Value, AcpError> {
        let (connection, events) = (&self.connection, &mut self.events);
        let answer = connection.wait(reply);
        tokio::pin!(answer);
        let answer = loop {
            tokio::select! {
                biased;
                Some(Arrived { event, .. }) = events.recv() => view.see(event, connection).await,
                answer = &mut answer => break answer,
            }
        };
        while let Ok(Arrived { event, .. }) = events.try_recv() {
            view.see(event, connection).await;
        }
        answer
    }

    pub async fn call(
        &mut self,
        view: &mut View,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, AcpError> {
        let (_, reply) = self.connection.start(method, params);
        tokio::time::timeout(timeout, self.answer(reply, view))
            .await
            .unwrap_or_else(|_| Err(AcpError::Timeout { method: method.to_owned(), seconds: timeout.as_secs() }))
    }

    /// Follow a prompt turn to its end. A question for a person and an urgent
    /// message end it early.
    pub async fn turn(
        &mut self,
        view: &mut View,
        session_id: &str,
        reply: Reply,
        inbox: &Inbox,
    ) -> Result<Value, AcpError> {
        let run_id = view.notes.run_id.clone();
        let (connection, events) = (&self.connection, &mut self.events);
        let cancel = || connection.notify("session/cancel", json!({ "sessionId": session_id }));
        let answer = connection.wait(reply);
        tokio::pin!(answer);
        let mut deadline = None;
        let mut urgent = false;
        let answer = loop {
            tokio::select! {
                biased;
                Some(Arrived { event, .. }) = events.recv() => {
                    view.see(event, connection).await;
                    if view.question.is_some() && deadline.is_none() {
                        cancel();
                        deadline = Some(Instant::now() + CANCEL_GRACE);
                    }
                }
                answer = &mut answer => break answer,
                () = inbox.urgent(&run_id), if deadline.is_none() => {
                    view.notes.add("urgent message from the orchestrator: interrupting the current turn").await;
                    cancel();
                    urgent = true;
                    deadline = Some(Instant::now() + CANCEL_GRACE);
                }
                () = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    if view.question.is_none() {
                        return Err(AcpError::Timeout { method: "session/cancel".into(), seconds: CANCEL_GRACE.as_secs() });
                    }
                    break Ok(json!({ "stopReason": "cancelled" }));
                }
            }
        };
        while let Ok(Arrived { event, .. }) = events.try_recv() {
            view.see(event, connection).await;
        }
        let mut answer = answer?;
        if urgent && answer["stopReason"] == "cancelled" {
            answer["stopReason"] = "end_turn".into();
        }
        Ok(answer)
    }
}

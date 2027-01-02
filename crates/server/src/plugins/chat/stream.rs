//! A turn for a client that reads events while it waits: `/chat`. The turn
//! ends when the client goes away.

use async_trait::async_trait;
use carrier_core::{json, Error, Result, Value};
use carrier_net::mask::masker;
use futures::channel::mpsc::UnboundedSender;

use super::heads::{Heads, Status, INTERRUPTED, SIGN_OF_LIFE};
use super::meter::{blocked, Standing};
use super::thread::Thread;
use super::turn::{Heard, Listener, Turn};
use crate::plugins::management::STARTED;

/// Where the events of a turn go. Nobody may be listening any more.
#[derive(Clone)]
pub struct Events(pub UnboundedSender<Value>);

impl Events {
    fn send(&self, event: Value) {
        let _ = self.0.unbounded_send(event);
    }
}

/// How a turn begins.
pub enum Input {
    Message(String),
    Answers(std::collections::BTreeMap<String, String>),
}

/// Marks the conversation as interrupted when the turn is dropped, because
/// nobody listens any more.
struct Unfinished {
    heads: Heads,
    thread: Option<String>,
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else { return };
        let heads = self.heads.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { heads.end(&thread, Status::Failed, Some(INTERRUPTED)).await });
        }
    }
}

/// Shows the turn to the client, and how it stands in the list.
pub struct Client {
    pub heads: Heads,
    pub events: Events,
}

/// The list of conversations is not worth the answer.
fn kept(result: Result<()>) {
    if let Err(error) = result {
        tracing::warn!(%error, "the list of conversations is not up to date");
    }
}

#[async_trait]
impl Listener for Client {
    async fn hear(&self, thread: &Thread, heard: Heard<'_>) {
        match heard {
            Heard::Text(content) => self.events.send(json!({ "type": "token", "content": content })),
            Heard::Result(call, called) => {
                if let Some(drafted) = &called.drafted {
                    if let Some(workflow) = drafted["workflow_id"].as_str() {
                        kept(self.heads.made_draft(&thread.id, workflow).await);
                    }
                    self.events.send(drafted.clone());
                }
                if call.name == "run_workflow" {
                    self.announce(&called.text);
                }
            }
            // Told at the end.
            Heard::Calls(_) | Heard::Asks => {}
        }
    }
}

impl Client {
    /// Tell the client about a run that was started, so that it can show it.
    fn announce(&self, text: &str) {
        let Ok(started) = serde_json::from_str::<Value>(text) else { return };
        if started["__event__"] == STARTED {
            self.events.send(json!({
                "type": STARTED,
                "run_id": started["run_id"],
                "workflow_id": started["workflow_id"],
                "workflow_name": started["workflow_name"],
            }));
        }
    }
}

pub struct Streamed(pub Turn<Client>);

impl Streamed {
    /// Run it; the last event says how it ended.
    pub async fn run(self, thread_id: String, input: Input) {
        let client = &self.0.listener;
        match self.0.standings().await {
            Ok(standings) => {
                if let Some(standing) = blocked(&standings) {
                    return client.events.send(json!({
                        "type": "error",
                        "code": "chat_limit",
                        "message": standing.refusal(),
                        "resets_at": standing.resets_at,
                        "usage": standing,
                    }));
                }
            }
            Err(error) => {
                tracing::error!(%error, "the limits of the chat could not be read");
                let why = "The limits of the chat cannot be read";
                return client.events.send(json!({ "type": "error", "message": why }));
            }
        }
        let mut unfinished = Unfinished { heads: client.heads.clone(), thread: None };
        let result = {
            let work = self.work(&thread_id, input, &mut unfinished.thread);
            tokio::pin!(work);
            let mut signs = tokio::time::interval_at(tokio::time::Instant::now() + SIGN_OF_LIFE, SIGN_OF_LIFE);
            loop {
                tokio::select! {
                    result = &mut work => break result,
                    _ = signs.tick() => kept(client.heads.still_working(&thread_id).await),
                }
            }
        };
        // Not of a conversation that is another one's, or goes on elsewhere.
        if unfinished.thread.take().is_some() {
            let (status, error) = match &result {
                Ok(thread) if thread.asked.is_empty() => (Status::Finished, None),
                Ok(_) => (Status::WaitingForInput, None),
                Err(error) => (Status::Failed, Some(masker().mask_text(&error.to_string()))),
            };
            kept(client.heads.end(&thread_id, status, error.as_deref()).await);
        }
        self.warn().await;
        let last = match result {
            Ok(thread) if thread.asked.is_empty() => json!({ "type": "done", "thread_id": thread_id }),
            Ok(thread) => json!({ "type": "ask_context", "questions": thread.questions(), "thread_id": thread_id }),
            Err(error) => {
                tracing::error!(thread = thread_id, %error, "a chat turn failed");
                json!({ "type": "error", "message": masker().mask_text(&error.to_string()) })
            }
        };
        client.events.send(last);
    }

    /// Say when a cap is nearly used up.
    async fn warn(&self) {
        match self.0.standings().await {
            Ok(standings) => {
                let near: Vec<_> = standings.into_iter().filter(Standing::is_near).collect();
                if !near.is_empty() {
                    self.0.listener.events.send(json!({ "type": "usage_warning", "usage": near }));
                }
            }
            Err(error) => tracing::warn!(%error, "the limits of the chat could not be read"),
        }
    }

    /// `begun` is set once the conversation is this turn's.
    async fn begin(&self, id: &str, input: Input, begun: &mut Option<String>) -> Result<Thread> {
        let (turn, mut said) = (&self.0, None);
        let mut thread = match input {
            Input::Message(text) => {
                let mut thread = turn.threads.open_or_begin(turn.caller(), id).await?;
                let text = masker().mask_text(&text);
                said = Some(text.clone());
                thread.say(text);
                thread
            }
            Input::Answers(answers) => {
                let mut thread = turn.threads.open(turn.caller(), id).await?;
                if thread.asked.is_empty() {
                    return Err(Error::Conflict(format!("Conversation '{id}' does not wait for answers")));
                }
                thread.resume(&answers);
                thread
            }
        };
        turn.save(&mut thread).await?;
        *begun = Some(id.to_owned());
        kept(turn.listener.heads.begin(turn.caller(), id, said.as_deref()).await);
        if said.is_some() {
            turn.meter.message(turn.caller().subject()).await?;
        }
        Ok(thread)
    }

    async fn work(&self, id: &str, input: Input, begun: &mut Option<String>) -> Result<Thread> {
        let mut thread = self.begin(id, input, begun).await?;
        self.0.go_on(&mut thread).await?;
        Ok(thread)
    }
}

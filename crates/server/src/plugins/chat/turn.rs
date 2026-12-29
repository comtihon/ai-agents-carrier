//! One turn of a conversation: the model and its tools take turns until the
//! model has nothing left to call, or asks the user.
//!
//! A plain loop. Its state is the conversation itself, stored before a tool
//! runs and after it, so a request can go on where another one, or another
//! process, stopped.

use carrier_core::model::Caller;
use carrier_core::ports::{ChatEvent, ChatMessage, ChatRequest, ChatRole, ToolCall, UsageKind, UsageLog};
use carrier_core::{json, Error, Result, Value};
use carrier_net::mask::masker;
use futures::channel::mpsc::UnboundedSender;
use futures::StreamExt;

use super::engine::{answering, Answering};
use super::heads::{Heads, Status, INTERRUPTED, SIGN_OF_LIFE};
use super::meter::{Meter, Standing};
use super::thread::{Asked, Thread, Threads};
use super::tools::{questions, Tools, ASK_USER};
use crate::plugins::management::STARTED;
use crate::sections::ChatSettings;
use crate::spending::answered;

const PROMPT: &str = include_str!("prompt.md");

/// Answers of the model within one turn.
const MAX_ROUNDS: usize = 50;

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

pub struct Turn {
    pub threads: Threads,
    pub heads: Heads,
    pub meter: Meter,
    pub settings: ChatSettings,
    pub tools: Tools,
    pub events: Events,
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

/// The first cap that is used up.
fn blocked(standings: &[Standing]) -> Option<&Standing> {
    // Whoever has two waits for the later one.
    standings.iter().filter(|standing| standing.is_blocked()).max_by_key(|standing| standing.resets_at)
}

impl Turn {
    /// Run it; the last event says how it ended.
    pub async fn run(self, thread_id: String, input: Input) {
        match self.standings().await {
            Ok(standings) => {
                if let Some(standing) = blocked(&standings) {
                    let whose = if standing.scope == super::meter::Kind::User { "Your" } else { "Your team's" };
                    let until = standing.resets_at.format("%Y-%m-%d %H:%M UTC");
                    return self.events.send(json!({
                        "type": "error",
                        "code": "chat_limit",
                        "message": format!("{whose} limit for the chat is used up until {until}"),
                        "resets_at": standing.resets_at,
                        "usage": standing,
                    }));
                }
            }
            Err(error) => {
                tracing::error!(%error, "the limits of the chat could not be read");
                return self
                    .events
                    .send(json!({ "type": "error", "message": "The limits of the chat cannot be read" }));
            }
        }
        let mut unfinished = Unfinished { heads: self.heads.clone(), thread: None };
        let result = {
            let work = self.work(&thread_id, input, &mut unfinished.thread);
            tokio::pin!(work);
            let mut signs = tokio::time::interval_at(tokio::time::Instant::now() + SIGN_OF_LIFE, SIGN_OF_LIFE);
            loop {
                tokio::select! {
                    result = &mut work => break result,
                    _ = signs.tick() => self.kept(self.heads.still_working(&thread_id).await),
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
            self.kept(self.heads.end(&thread_id, status, error.as_deref()).await);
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
        self.events.send(last);
    }

    /// The list of conversations is not worth the answer.
    fn kept(&self, result: Result<()>) {
        if let Err(error) = result {
            tracing::warn!(%error, "the list of conversations is not up to date");
        }
    }

    async fn standings(&self) -> Result<Vec<Standing>> {
        self.meter.standings(&self.settings, self.caller().subject()).await
    }

    /// Say when a cap is nearly used up.
    async fn warn(&self) {
        match self.standings().await {
            Ok(standings) => {
                let near: Vec<_> = standings.into_iter().filter(Standing::is_near).collect();
                if !near.is_empty() {
                    self.events.send(json!({ "type": "usage_warning", "usage": near }));
                }
            }
            Err(error) => tracing::warn!(%error, "the limits of the chat could not be read"),
        }
    }

    fn caller(&self) -> &Caller {
        &self.tools.ctx.caller
    }

    /// `begun` is set once the conversation is this turn's.
    async fn begin(&self, id: &str, input: Input, begun: &mut Option<String>) -> Result<Thread> {
        let mut said = None;
        let mut thread = match input {
            Input::Message(text) => {
                let mut thread = self.threads.open_or_begin(self.caller(), id).await?;
                let text = masker().mask_text(&text);
                said = Some(text.clone());
                thread.say(text);
                thread
            }
            Input::Answers(answers) => {
                let mut thread = self.threads.open(self.caller(), id).await?;
                if thread.asked.is_empty() {
                    return Err(Error::Conflict(format!("Conversation '{id}' does not wait for answers")));
                }
                thread.resume(&answers);
                thread
            }
        };
        self.threads.save(&mut thread).await?;
        *begun = Some(id.to_owned());
        self.kept(self.heads.begin(self.caller(), id, said.as_deref()).await);
        if said.is_some() {
            self.meter.message(self.caller().subject()).await?;
        }
        Ok(thread)
    }

    async fn work(&self, id: &str, input: Input, begun: &mut Option<String>) -> Result<Thread> {
        let mut thread = self.begin(id, input, begun).await?;
        let engine = self.settings.engine_for(self.caller().subject());
        let llm = answering(&self.tools.ctx, engine, self.tools.allowed.clone()).await?;
        for _ in 0..MAX_ROUNDS {
            let mut messages = vec![self.prompt().await?];
            messages.extend(thread.messages.iter().cloned());
            let tools = self.tools.specs().await?;
            let request = ChatRequest { model: llm.model.clone(), messages, tools, ..ChatRequest::default() };
            let message = self.answer(&llm, request).await?;
            let calls = message.tool_calls.clone();
            thread.messages.push(message);
            // Before any tool: of two requests for one conversation only the
            // one that stored its calls runs them.
            self.threads.save(&mut thread).await?;
            if calls.is_empty() {
                return Ok(thread);
            }
            self.run_tools(&mut thread, calls).await?;
            if !thread.asked.is_empty() {
                return Ok(thread);
            }
        }
        Err(Error::Conflict(format!(
            "The assistant stopped after {MAX_ROUNDS} rounds of tool calls without an answer; send another message to \
             let it go on"
        )))
    }

    /// The next message of the model, shown while it is written. A client that
    /// goes away drops this, which ends the request to the model.
    async fn answer(&self, llm: &Answering, request: ChatRequest) -> Result<ChatMessage> {
        let mut parts = llm.llm.chat_stream(request).await?;
        // A secret may be cut in two between parts.
        let mut masked = masker().stream();
        let answer = loop {
            match parts.next().await {
                Some(Ok(ChatEvent::Text(text))) => self.show(masked.push(&text)),
                Some(Ok(ChatEvent::Done(answer))) => break Ok(answer),
                Some(Err(error)) => break Err(error),
                None => break Err(Error::Upstream("The model's answer ended early; send the message again".into())),
            }
        };
        self.show(masked.finish());
        let answer = answer?;
        if !llm.is_counted {
            let used = answered(self.caller(), UsageKind::Chat, &answer.usage);
            self.tools.ctx.app.usage.record(used).await;
        }
        // An answer that is there is shown, also when it cannot be counted.
        if let Err(error) = self.meter.answer(self.caller().subject(), &self.settings.prices, &answer).await {
            tracing::error!(%error, "an answer in the chat has no cost counted");
        }
        let mut message = answer.message;
        message.content = masker().mask_text(&message.content);
        Ok(message)
    }

    fn show(&self, content: String) {
        if !content.is_empty() {
            self.events.send(json!({ "type": "token", "content": content }));
        }
    }

    async fn run_tools(&self, thread: &mut Thread, calls: Vec<ToolCall>) -> Result<()> {
        // Asked at the end, when the results of the other calls are there.
        let (asks, others): (Vec<_>, Vec<_>) = calls.into_iter().partition(|call| call.name == ASK_USER);
        for call in others {
            let (tools, id, name) = (self.tools.clone(), call.id.clone(), call.name.clone());
            // On its own: a client that goes away must not stop a change
            // half way.
            let running = tokio::spawn(async move { tools.call(&call).await });
            let called = running.await.unwrap_or_else(|error| format!("Error: {name} failed: {error}").into());
            if let Some(drafted) = called.drafted {
                if let Some(workflow) = drafted["workflow_id"].as_str() {
                    self.kept(self.heads.made_draft(&thread.id, workflow).await);
                }
                self.events.send(drafted);
            }
            let text = called.text;
            if name == "run_workflow" {
                self.announce(&text);
            }
            thread.answer(&id, text);
            self.threads.save(thread).await?;
        }
        if asks.is_empty() {
            return Ok(());
        }
        for call in asks {
            match questions(&call) {
                Some(questions) => thread.asked.push(Asked { call_id: call.id, questions }),
                None => thread.answer(&call.id, "Error: questions must be a list with at least one text"),
            }
        }
        self.threads.save(thread).await
    }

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

    /// With the workflows the caller may know of.
    async fn prompt(&self) -> Result<ChatMessage> {
        let workflows = self.tools.ctx.app.workflows.list(self.caller()).await?;
        let mut text = PROMPT.trim().to_owned();
        if !workflows.is_empty() {
            text.push_str("\n\nAvailable workflows:");
        }
        for workflow in &workflows {
            let about = json!(workflow.description);
            text.push_str(&format!("\n- **{}**: {}", workflow.id, about.as_str().unwrap_or_default().trim()));
        }
        let drafts = self.tools.ctx.app.drafts.of(self.caller()).await?;
        if !drafts.is_empty() {
            let ids: Vec<&str> = drafts.iter().map(|draft| draft.workflow_id.as_str()).collect();
            text.push_str(&format!("\n\nDrafts the user has not published: {}", ids.join(", ")));
        }
        Ok(ChatMessage::new(ChatRole::System, text))
    }
}

//! One turn of a conversation: the model and its tools take turns until the
//! model has nothing left to call, or asks the user.
//!
//! A plain loop. Its state is the conversation itself, stored before a tool
//! runs and after it, so a request can go on where another one, or another
//! process, stopped.

use carrier_core::model::Caller;
use carrier_core::ports::{ChatEvent, ChatMessage, ChatRequest, ChatRole, Llm, ToolCall};
use carrier_core::{json, Error, Result, Value};
use carrier_net::mask::masker;
use futures::channel::mpsc::UnboundedSender;
use futures::StreamExt;

use super::thread::{Asked, Thread, Threads};
use super::tools::{questions, Tools, ASK_USER};
use crate::plugins::management::STARTED;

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
    pub tools: Tools,
    pub events: Events,
}

impl Turn {
    /// Run it; the last event says how it ended.
    pub async fn run(self, thread_id: String, input: Input) {
        let last = match self.work(&thread_id, input).await {
            Ok(thread) if thread.asked.is_empty() => json!({ "type": "done", "thread_id": thread_id }),
            Ok(thread) => json!({ "type": "ask_context", "questions": thread.questions(), "thread_id": thread_id }),
            Err(error) => {
                tracing::error!(thread = thread_id, %error, "a chat turn failed");
                json!({ "type": "error", "message": masker().mask_text(&error.to_string()) })
            }
        };
        self.events.send(last);
    }

    fn caller(&self) -> &Caller {
        &self.tools.ctx.caller
    }

    async fn begin(&self, id: &str, input: Input) -> Result<Thread> {
        let mut thread = match input {
            Input::Message(text) => {
                let mut thread = self.threads.open_or_begin(self.caller(), id).await?;
                thread.say(masker().mask_text(&text));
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
        Ok(thread)
    }

    async fn work(&self, id: &str, input: Input) -> Result<Thread> {
        let mut thread = self.begin(id, input).await?;
        let llm = self.tools.ctx.app.llms.get(None)?;
        for _ in 0..MAX_ROUNDS {
            let mut messages = vec![self.prompt().await?];
            messages.extend(thread.messages.iter().cloned());
            let request = ChatRequest { messages, tools: self.tools.specs().await?, ..ChatRequest::default() };
            let message = self.answer(&*llm, request).await?;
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
    async fn answer(&self, llm: &dyn Llm, request: ChatRequest) -> Result<ChatMessage> {
        let mut parts = llm.chat_stream(request).await?;
        // A secret may be cut in two between parts.
        let mut masked = masker().stream();
        let answer = loop {
            match parts.next().await {
                Some(Ok(ChatEvent::Text(text))) => self.show(masked.push(&text)),
                Some(Ok(ChatEvent::Done(answer))) => break Ok(answer.message),
                Some(Err(error)) => break Err(error),
                None => break Err(Error::Upstream("The model's answer ended early; send the message again".into())),
            }
        };
        self.show(masked.finish());
        let mut message = answer?;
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
            let text = running.await.unwrap_or_else(|error| format!("Error: {name} failed: {error}"));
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
        Ok(ChatMessage::new(ChatRole::System, text))
    }
}

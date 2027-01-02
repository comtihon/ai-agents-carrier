//! One turn of a conversation: the model and its tools take turns until the
//! model has nothing left to call, or asks the user.
//!
//! A plain loop. Its state is the conversation itself, stored before a tool
//! runs and after it, so it can go on where another request, or another
//! process, stopped. A [`Listener`] shows what happens.

use async_trait::async_trait;
use carrier_core::model::Caller;
use carrier_core::ports::{ChatEvent, ChatMessage, ChatRequest, ChatRole, ToolCall, UsageKind, UsageLog};
use carrier_core::{json, Error, Result};
use carrier_net::mask::masker;
use futures::StreamExt;

use super::authors;
use super::engine::{answering, Answering};
use super::meter::{Meter, Standing};
use super::thread::{Asked, Thread, Threads};
use super::tools::{questions, Called, Purpose, Tools, ASK_USER};
use super::work;
use crate::sections::ChatSettings;
use crate::spending::answered;

const PROMPT: &str = include_str!("prompt.md");

/// Answers of the model within one turn.
const MAX_ROUNDS: usize = 50;

/// What happens in a turn. Everything but a text is told before the
/// conversation is stored with it.
pub enum Heard<'a> {
    /// A piece of an answer, without secrets.
    Text(String),
    /// These are about to run, without a call of [`ASK_USER`].
    Calls(Vec<&'a ToolCall>),
    Result(&'a ToolCall, &'a Called),
    /// The conversation waits for answers now.
    Asks,
}

/// Shows a turn to whoever wants to see it.
#[async_trait]
pub trait Listener: Send + Sync {
    async fn hear(&self, thread: &Thread, heard: Heard<'_>);

    /// `thread` is stored next, with whatever is added to it here.
    fn storing(&self, thread: &mut Thread) {
        let _ = thread;
    }

    /// What was given to [`Self::storing`] last is stored.
    fn stored(&self) {}
}

pub struct Turn<L> {
    pub threads: Threads,
    pub meter: Meter,
    pub settings: ChatSettings,
    pub tools: Tools,
    pub listener: L,
}

impl<L: Listener> Turn<L> {
    pub fn caller(&self) -> &Caller {
        &self.tools.ctx.caller
    }

    /// How the caller stands within their caps.
    pub async fn standings(&self) -> Result<Vec<Standing>> {
        self.meter.standings(&self.settings, self.caller().subject()).await
    }

    pub async fn save(&self, thread: &mut Thread) -> Result<()> {
        self.listener.storing(thread);
        self.threads.save(thread).await?;
        self.listener.stored();
        Ok(())
    }

    /// Let the model go on with `thread`, which ends with something to answer.
    pub async fn go_on(&self, thread: &mut Thread) -> Result<()> {
        let engine = self.settings.engine_for(self.caller().subject());
        let llm = answering(&self.tools.ctx, engine, self.tools.allowed.clone()).await?;
        for _ in 0..MAX_ROUNDS {
            let mut messages = vec![self.prompt(thread).await?];
            messages.extend(thread.for_model());
            let tools = self.tools.specs().await?;
            let request = ChatRequest { model: llm.model.clone(), messages, tools, ..ChatRequest::default() };
            let message = self.answer(thread, &llm, request).await?;
            // Asked at the end, when the results of the other calls are there.
            let (asks, calls): (Vec<_>, Vec<_>) =
                message.tool_calls.iter().cloned().partition(|call| call.name == ASK_USER);
            thread.messages.push(message);
            if !calls.is_empty() {
                self.listener.hear(thread, Heard::Calls(calls.iter().collect())).await;
            }
            // Before any tool: of two requests for one conversation only the
            // one that stored its calls runs them.
            self.save(thread).await?;
            if calls.is_empty() && asks.is_empty() {
                return Ok(());
            }
            for call in calls {
                self.run_tool(thread, call).await?;
            }
            self.ask(thread, asks).await?;
            if !thread.asked.is_empty() {
                return Ok(());
            }
        }
        Err(Error::Conflict(format!(
            "The assistant stopped after {MAX_ROUNDS} rounds of tool calls without an answer; send another message to \
             let it go on"
        )))
    }

    /// The next message of the model, shown while it is written. Whoever
    /// drops this ends the request to the model.
    async fn answer(&self, thread: &Thread, llm: &Answering, request: ChatRequest) -> Result<ChatMessage> {
        let mut parts = llm.llm.chat_stream(request).await?;
        // A secret may be cut in two between parts.
        let mut masked = masker().stream();
        let answer = loop {
            match parts.next().await {
                Some(Ok(ChatEvent::Text(text))) => self.show(thread, masked.push(&text)).await,
                Some(Ok(ChatEvent::Done(answer))) => break Ok(answer),
                Some(Err(error)) => break Err(error),
                None => break Err(Error::Upstream("The model's answer ended early; send the message again".into())),
            }
        };
        self.show(thread, masked.finish()).await;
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

    async fn show(&self, thread: &Thread, text: String) {
        if !text.is_empty() {
            self.listener.hear(thread, Heard::Text(text)).await;
        }
    }

    async fn run_tool(&self, thread: &mut Thread, call: ToolCall) -> Result<()> {
        // On its own: whoever goes away must not stop a change half way.
        let (tools, its) = (self.tools.clone(), call.clone());
        let running = tokio::spawn(async move { tools.call(&its).await });
        let called = running.await.unwrap_or_else(|error| Called::failed(&format!("{} failed: {error}", call.name)));
        self.listener.hear(thread, Heard::Result(&call, &called)).await;
        thread.answer(&call.id, called.text);
        self.save(thread).await
    }

    async fn ask(&self, thread: &mut Thread, asks: Vec<ToolCall>) -> Result<()> {
        if asks.is_empty() {
            return Ok(());
        }
        for call in asks {
            match questions(&call) {
                Some(questions) => thread.asked.push(Asked { call_id: call.id, questions }),
                None => thread.answer(&call.id, "Error: questions must be a list with at least one text"),
            }
        }
        if !thread.asked.is_empty() {
            self.listener.hear(thread, Heard::Asks).await;
        }
        self.save(thread).await
    }

    /// With the workflows the caller may know of.
    async fn prompt(&self, thread: &Thread) -> Result<ChatMessage> {
        let mut workflows = self.tools.ctx.app.workflows.list(self.caller()).await?;
        // Only a place for what `start_work` starts.
        workflows.retain(|workflow| !workflow.is_chat_work());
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
        match &self.tools.purpose {
            Purpose::Session(work) if self.tools.may(work::START) => text.push_str(&work.prompt(self.caller()).await?),
            _ => {}
        }
        if thread.has_several_writers() {
            text.push_str(authors::PROMPT);
        }
        Ok(ChatMessage::new(ChatRole::System, text))
    }
}

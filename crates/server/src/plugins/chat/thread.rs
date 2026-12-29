//! A conversation, stored after every step of it.

use std::sync::Arc;

use carrier_core::model::{Caller, Document};
use carrier_core::ports::{ChatMessage, ChatRole, Repository};
use carrier_core::{json, Error, Result, Value};
use serde::{Deserialize, Serialize};

use super::heads::{title_of, Head, Status};
use crate::drafts::owner_key as owner;

/// Questions the assistant waits on, of one call of `ask_user`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Asked {
    pub call_id: String,
    pub questions: Vec<String>,
}

/// One conversation of one caller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Thread {
    pub id: String,
    /// Whose conversation it is: nobody else can read or continue it.
    owner: String,
    /// Without the system prompt, which is made anew for every question.
    pub messages: Vec<ChatMessage>,
    /// Not empty while the conversation waits for `/chat/resume`.
    pub asked: Vec<Asked>,
    /// Raised by every write, so that two requests at the same time cannot
    /// both continue the conversation.
    revision: u64,
}

impl Document for Thread {
    const COLLECTION: &'static str = "chat_threads";
    const KIND: &'static str = "conversation";

    fn id(&self) -> &str {
        &self.id
    }
}

/// Characters of a conversation that are kept. Below what a model takes in,
/// and far below what the database stores in one document.
const MAX_CHARS: usize = 600_000;

const INTERRUPTED: &str =
    "This call was interrupted and its result is not known. Check what it did before you repeat it.";

fn size(message: &ChatMessage) -> usize {
    message.content.len() + message.tool_calls.iter().map(|call| call.arguments.to_string().len()).sum::<usize>()
}

/// The answer to a call of a tool.
fn result(call_id: &str, text: impl Into<String>) -> ChatMessage {
    ChatMessage { tool_call_id: Some(call_id.to_owned()), ..ChatMessage::new(ChatRole::Tool, text) }
}

impl Thread {
    /// Add what the user wrote. Calls nobody answered get an answer first:
    /// models refuse a conversation with an open call.
    pub fn say(&mut self, text: String) {
        for asked in std::mem::take(&mut self.asked) {
            self.answer(&asked.call_id, "The user did not answer the questions and wrote something else.");
        }
        self.close_open_calls();
        self.messages.push(ChatMessage::new(ChatRole::User, text));
        self.trim();
    }

    /// Add the result of a call.
    pub fn answer(&mut self, call_id: &str, text: impl Into<String>) {
        self.messages.push(result(call_id, text));
    }

    /// Add the answers to the open questions, by their number over all of
    /// them.
    pub fn resume(&mut self, answers: &std::collections::BTreeMap<String, String>) {
        let mut number = 0;
        for asked in std::mem::take(&mut self.asked) {
            let mut lines = Vec::new();
            for question in &asked.questions {
                let answer = answers.get(&number.to_string()).map_or("", |answer| answer.trim());
                lines.push(format!("Q: {question}\nA: {answer}"));
                number += 1;
            }
            self.answer(&asked.call_id, lines.join("\n"));
        }
        self.close_open_calls();
    }

    /// Its entry in the list, for one from before there was a list.
    pub fn head(&self) -> Head {
        let first = self.messages.iter().find(|message| message.role == ChatRole::User);
        let status = match self.messages.last() {
            None => Status::NotStarted,
            Some(_) if !self.asked.is_empty() => Status::WaitingForInput,
            Some(_) => Status::Finished,
        };
        let title = first.map(|message| title_of(&message.content)).unwrap_or_default();
        Head::of_old(&self.id, &self.owner, title, status)
    }

    /// The open questions, in the order of their numbers.
    pub fn questions(&self) -> Vec<&str> {
        self.asked.iter().flat_map(|asked| &asked.questions).map(String::as_str).collect()
    }

    fn close_open_calls(&mut self) {
        let Some(last) = self.messages.iter().rposition(|m| m.role == ChatRole::Assistant) else { return };
        let answered = |id: &str| self.messages[last..].iter().any(|m| m.tool_call_id.as_deref() == Some(id));
        let calls = &self.messages[last].tool_calls;
        let open: Vec<ChatMessage> =
            calls.iter().filter(|call| !answered(&call.id)).map(|call| result(&call.id, INTERRUPTED)).collect();
        self.messages.extend(open);
    }

    /// Forget the oldest turns when it gets too long. Always whole turns: a
    /// result without its call is refused as well.
    fn trim(&mut self) {
        let mut chars: usize = self.messages.iter().map(size).sum();
        let mut keep = 0;
        let starts: Vec<usize> =
            (1..self.messages.len()).filter(|i| self.messages[*i].role == ChatRole::User).collect();
        for start in starts {
            if chars <= MAX_CHARS {
                break;
            }
            chars -= self.messages[keep..start].iter().map(size).sum::<usize>();
            keep = start;
        }
        self.messages.drain(..keep);
    }
}

/// The stored conversations.
#[derive(Clone)]
pub struct Threads(pub Arc<dyn Repository<Thread>>);

impl Threads {
    /// The conversation `id` of `caller`; another one's is not there.
    pub async fn open(&self, caller: &Caller, id: &str) -> Result<Thread> {
        self.find(caller, id).await?.ok_or_else(|| missing(id))
    }

    /// Like [`Self::open`], begun when it does not exist.
    pub async fn open_or_begin(&self, caller: &Caller, id: &str) -> Result<Thread> {
        if let Some(thread) = self.find(caller, id).await? {
            return Ok(thread);
        }
        let thread =
            Thread { id: id.to_owned(), owner: owner(caller), messages: Vec::new(), asked: Vec::new(), revision: 0 };
        self.0.insert(&thread).await?;
        Ok(thread)
    }

    async fn find(&self, caller: &Caller, id: &str) -> Result<Option<Thread>> {
        match self.0.get(id).await? {
            Some(thread) if thread.owner != owner(caller) => Err(missing(id)),
            found => Ok(found),
        }
    }

    /// Store the next state of `thread`. [`Error::Conflict`] when another
    /// request continued it meanwhile; that one goes on, this one has to stop.
    pub async fn save(&self, thread: &mut Thread) -> Result<()> {
        let read: Value = json!(thread.revision);
        thread.revision += 1;
        if self.0.replace_if(thread, "revision", &read).await? {
            return Ok(());
        }
        Err(Error::Conflict(format!(
            "Conversation '{}' is already being continued by another request; wait for its answer",
            thread.id
        )))
    }
}

fn missing(id: &str) -> Error {
    Error::NotFound(format!("Conversation '{id}' not found; start a new one"))
}

#[cfg(test)]
mod tests {
    use carrier_core::ports::ToolCall;

    use super::*;

    fn thread(messages: Vec<ChatMessage>) -> Thread {
        Thread { id: "t".into(), owner: "system".into(), messages, asked: Vec::new(), revision: 0 }
    }

    fn calls(ids: &[&str]) -> ChatMessage {
        let call = |id: &&str| ToolCall { id: (*id).into(), name: "x".into(), arguments: json!({}) };
        ChatMessage { tool_calls: ids.iter().map(call).collect(), ..ChatMessage::new(ChatRole::Assistant, "") }
    }

    #[test]
    fn a_cut_off_turn_is_closed_before_the_next_one() {
        let mut thread = thread(vec![ChatMessage::new(ChatRole::User, "go"), calls(&["a", "b"]), result("a", "done")]);
        thread.say("still there?".into());
        let shown: Vec<_> = thread.messages.iter().map(|m| (m.tool_call_id.as_deref(), m.content.as_str())).collect();
        assert_eq!(shown[2..], [(Some("a"), "done"), (Some("b"), INTERRUPTED), (None, "still there?")]);
    }

    #[test]
    fn answers_are_numbered_over_all_questions() {
        let mut thread = thread(vec![calls(&["a", "b"])]);
        thread.asked = vec![
            Asked { call_id: "a".into(), questions: vec!["Which?".into()] },
            Asked { call_id: "b".into(), questions: vec!["When?".into(), "Why?".into()] },
        ];
        assert_eq!(thread.questions(), ["Which?", "When?", "Why?"]);
        thread.resume(&[("0".to_owned(), " this ".to_owned()), ("2".to_owned(), "so".to_owned())].into());
        assert_eq!(
            thread.messages[1..],
            [result("a", "Q: Which?\nA: this"), result("b", "Q: When?\nA: \nQ: Why?\nA: so")]
        );
        assert!(thread.asked.is_empty());
    }

    #[test]
    fn only_whole_turns_are_forgotten() {
        let long = "x".repeat(MAX_CHARS / 2);
        let mut thread = thread(vec![
            ChatMessage::new(ChatRole::User, long.clone()),
            calls(&["a"]),
            result("a", long),
            ChatMessage::new(ChatRole::User, "second"),
        ]);
        thread.say("third".into());
        let shown: Vec<_> = thread.messages.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(shown, ["second", "third"]);
    }
}

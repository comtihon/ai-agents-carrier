//! Tells a session what happens in a turn, in numbered updates.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use carrier_agents::conversations::{redact, redact_fields};
use carrier_chat::{End, Numbered, Question, ToolKind, ToolStatus, ToolUpdate, Update};
use carrier_core::ports::{ChatRole, ToolCall};
use carrier_core::{json, Value};
use carrier_net::mask::{masker, REDACTED};
use tokio::sync::mpsc::UnboundedSender;

use crate::plugins::chat::thread::Thread;
use crate::plugins::chat::turn::{Heard, Listener};

/// Numbers left out when another process goes on. More than can have been told
/// since the conversation was stored and not have arrived: a number must never
/// mean two things.
const LEFT_OUT: u64 = 1000;

/// The argument of carrier's own tools that is there to carry a credential,
/// which has any name in it.
const CREDENTIAL: &str = "auth_json";

struct State {
    /// The last number given out, and the last one sent.
    last: u64,
    sent: u64,
    /// What the session has not stored yet.
    journal: Vec<Numbered>,
    is_open: bool,
}

impl State {
    fn tell(&mut self, update: Update) {
        if self.is_open {
            self.last += 1;
            self.journal.push(Numbered { frame: self.last, update });
        }
    }
}

/// What a tool did is sent once the conversation is stored with it, so that
/// the transcript shows nothing that the conversation does not know of.
///
/// Nothing is told with a secret in it. Texts, results, questions and errors
/// come here masked; the arguments of calls and the drafts do not, because the
/// tools and the model need them as they are.
#[derive(Clone)]
pub struct Teller {
    state: Arc<Mutex<State>>,
    updates: UnboundedSender<Numbered>,
}

impl Teller {
    /// `last`: the number of the last update that was stored.
    pub fn new(updates: UnboundedSender<Numbered>, last: u64) -> Self {
        let state = State { last, sent: last, journal: Vec::new(), is_open: false };
        Self { state: Arc::new(Mutex::new(state)), updates }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A turn begins: what is told from now on is part of it.
    pub fn open(&self) {
        self.state().is_open = true;
    }

    /// Send what an earlier process told and the session has not stored, with
    /// the numbers it had. `last`: the last one that process is known to have
    /// given out.
    pub fn repeat(&self, journal: Vec<Numbered>, last: u64) {
        let mut state = self.state();
        state.journal.extend(journal);
        self.send(&mut state);
        state.last = state.last.max(last) + LEFT_OUT;
        state.sent = state.last;
    }

    pub fn tell(&self, update: Update) {
        self.state().tell(update);
    }

    /// The last update of a turn. Nothing is told after it, whatever still
    /// runs.
    pub fn end(&self, end: End) {
        let mut state = self.state();
        state.tell(Update::Ended(end));
        self.send(&mut state);
        state.is_open = false;
    }

    pub fn send_all(&self) {
        self.send(&mut self.state());
    }

    fn send(&self, state: &mut State) {
        for update in state.journal.iter().filter(|update| update.frame > state.sent) {
            // Nobody listens any more: whoever comes next finds the journal.
            let _ = self.updates.send(update.clone());
        }
        state.sent = state.last;
    }

    /// The session has everything up to `frame`.
    pub fn forget(&self, frame: u64) {
        self.state().journal.retain(|update| update.frame > frame);
    }
}

#[async_trait]
impl Listener for Teller {
    async fn hear(&self, thread: &Thread, heard: Heard<'_>) {
        match heard {
            Heard::Text(text) => {
                self.tell(Update::Text { text, is_thought: false });
                self.send_all();
            }
            Heard::Calls(calls) => {
                for call in calls {
                    self.tell(Update::Tool { call: name_of(thread, call), change: begun(call) });
                }
            }
            Heard::Result(call, called) => {
                let status = if called.is_failed { ToolStatus::Failed } else { ToolStatus::Completed };
                let change =
                    ToolUpdate { status: Some(status), output: Some(called.text.clone()), ..ToolUpdate::default() };
                self.tell(Update::Tool { call: name_of(thread, call), change });
                if let Some(mut data) = called.drafted.clone() {
                    let workflow_id = data["workflow_id"].as_str().unwrap_or_default().to_owned();
                    if let Value::Object(fields) = &mut data {
                        fields.remove("type");
                    }
                    self.tell(Update::Draft { workflow_id, data: masker().mask_value(data) });
                }
            }
            Heard::Asks => {
                let question = |text: &str| Question { question: text.to_owned(), options: Vec::new() };
                let questions = thread.questions().into_iter().map(question).collect();
                self.tell(Update::Question { request: request_of(thread), questions });
            }
        }
    }

    fn storing(&self, thread: &mut Thread) {
        if let Some(progress) = &mut thread.progress {
            let state = self.state();
            progress.journal.clone_from(&state.journal);
            progress.last = state.last;
        }
    }

    fn stored(&self) {
        self.send_all();
    }
}

/// How the session knows `call`. Some models number their calls anew in every
/// message.
pub fn name_of(thread: &Thread, call: &ToolCall) -> String {
    let message = thread.messages.iter().rposition(|message| message.role == ChatRole::Assistant);
    format!("{}.{}", message.unwrap_or_default(), call.id)
}

/// Names the questions `thread` waits with.
pub fn request_of(thread: &Thread) -> Value {
    json!([thread.messages.len(), thread.asked.first().map(|asked| &asked.call_id)])
}

fn begun(call: &ToolCall) -> ToolUpdate {
    let input = shown(&call.arguments);
    ToolUpdate {
        title: Some(masker().mask_text(&call.name)),
        tool_kind: Some(kind_of(&call.name)),
        status: Some(ToolStatus::InProgress),
        input: Some(serde_json::to_string_pretty(&input).unwrap_or_default()),
        ..ToolUpdate::default()
    }
}

/// The arguments of a call without secrets, whether a field, a format or the
/// text around them gives them away.
fn shown(arguments: &Value) -> Value {
    /// Text by text: in the JSON as a whole the end of a line is no longer one,
    /// and what follows it would be hidden too.
    fn walk(value: Value) -> Value {
        match value {
            Value::String(text) => redact(&text).into(),
            Value::Array(items) => items.into_iter().map(walk).collect(),
            Value::Object(fields) => Value::Object(
                fields.into_iter().map(|(name, value)| (masker().mask_text(&name), walk(value))).collect(),
            ),
            other => other,
        }
    }
    let mut arguments = redact_fields(arguments, false);
    if let Some(credential) = arguments.get_mut(CREDENTIAL).filter(|value| value.as_str() != Some("")) {
        *credential = REDACTED.into();
    }
    walk(arguments)
}

/// For the icon only, from how carrier names its tools.
fn kind_of(tool: &str) -> ToolKind {
    match tool.split('_').next().unwrap_or_default() {
        "list" | "get" | "read" | "preview" => ToolKind::Read,
        "create" | "update" | "edit" | "save" | "add" | "import" | "set" => ToolKind::Edit,
        "delete" => ToolKind::Delete,
        "run" | "retry" | "restart" | "terminate" => ToolKind::Execute,
        "brain" => ToolKind::Search,
        _ => ToolKind::Other,
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;

    fn text(text: &str) -> Update {
        Update::Text { text: text.into(), is_thought: false }
    }

    #[test]
    fn what_another_process_told_keeps_its_numbers_and_none_is_used_again() {
        let (sender, mut updates) = unbounded_channel();
        let teller = Teller::new(sender, 3);
        teller.open();
        teller.repeat(vec![Numbered { frame: 4, update: text("a") }, Numbered { frame: 5, update: text("b") }], 5);
        teller.tell(text("c"));
        teller.send_all();
        teller.end(End::Done);
        teller.tell(text("too late"));
        teller.send_all();
        let told: Vec<_> = std::iter::from_fn(|| updates.try_recv().ok()).map(|update| update.frame).collect();
        assert_eq!(told, [4, 5, 1006, 1007]);
    }
}

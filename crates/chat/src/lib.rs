//! Persistent development chat sessions: the transcript, the plan and the live
//! changes of a conversation with a coding agent (chat protocol v1).
//!
//! [`Chats`] is what routes call: it knows whose a session is, and has every
//! session with work followed by one process. [`Chat`] is one session as the
//! process that follows its agent sees it. What is stored goes through the
//! ports of `carrier-core`, and of carrier's crates this one depends on nothing
//! else, so it can be moved out of carrier. Agents are reached through
//! [`AgentBackend`], whose implementation also masks secrets before handing any
//! text over. A session that names no agent is one with the assistant.
//!
//! The serde form of the types here **is** the wire format. [`Session`] is
//! stored without its goal and progress: both come from the [`Plan`].

mod answer;
mod backend;
mod changes;
mod chat;
mod chats;
mod edit;
mod entry;
mod event;
mod follower;
mod lease;
mod live;
mod long_text;
mod once;
mod origin;
mod pages;
mod plan;
mod run;
mod session;

pub use answer::Answer;
pub use backend::{
    Admission, AgentBackend, AgentLink, AgentOffer, End, Message, ModelOffer, Numbered, Opened, TurnKind, TurnSlot,
    Update,
};
pub use changes::{Change, Frame, ToolUpdate};
pub use chat::{Chat, ChatStores, NewSession, Snapshot};
pub use chats::{owner_of, Chats, NewChat, Page, SessionChange, Watch};
pub use entry::{
    Attachment, Blob, Delivery, Entry, EntryKind, NoticeLevel, PermissionOption, Question, ToolCall, ToolKind,
    ToolStatus,
};
pub use event::{Append, Cursor, Event};
pub use live::LiveLog;
pub use once::{OpId, Operations};
pub use pages::EntryPage;
pub use plan::{
    Author, CurrentItem, ItemAgent, ItemStatus, ItemUpdate, NewItem, Plan, PlanChange, PlanItem, PlanOp, PlanSummary,
};
pub use run::{GivenAnswer, NewAsk, RunAsk, RunJob, RunReport, SessionRun, WorkView};
pub use session::{AgentChoice, Connection, Seen, Session, SessionState, SessionView, StoredSession};

//! Persistent development chat sessions: the transcript, the plan and the live
//! changes of a conversation with a coding agent (chat protocol v1).
//!
//! [`Chat`] is one session as the process that follows its agent sees it. What
//! it stores goes through the ports of `carrier-core`, and of carrier's crates
//! this one depends on nothing else, so it can be moved out of carrier. Routes,
//! access checks and the connection to an agent are up to its user, who also
//! masks secrets before handing any text over.
//!
//! The serde form of the types here **is** the wire format. [`Session`] is
//! stored without its goal and progress: both come from the [`Plan`].

mod changes;
mod chat;
mod edit;
mod entry;
mod event;
mod live;
mod long_text;
mod once;
mod origin;
mod pages;
mod plan;
mod session;

pub use changes::{Change, Frame, ToolUpdate};
pub use chat::{Answer, Chat, ChatStores, NewSession, Snapshot};
pub use entry::{
    Attachment, Blob, Delivery, Entry, EntryKind, NoticeLevel, PermissionOption, Question, ToolCall, ToolKind,
    ToolStatus,
};
pub use event::{Append, Cursor, Event};
pub use live::LiveLog;
pub use once::{OpId, Operations};
pub use pages::EntryPage;
pub use plan::{Author, CurrentItem, ItemStatus, ItemUpdate, NewItem, Plan, PlanChange, PlanItem, PlanOp, PlanSummary};
pub use session::{AgentChoice, Connection, Seen, Session, SessionState, SessionView, StoredSession};

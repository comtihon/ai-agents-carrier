//! Approvals of destructive data source calls: every call leaves a case that a
//! person, or a meta-LLM with a long enough record to go by, decides.

mod advice;
mod announce;
mod case;
mod desk;
mod service;
mod tool_calls;

#[cfg(test)]
mod tests;

pub use case::{
    history_key, Advice, ApprovalCase, CaseStatus, ChangeKind, ChangePlan, DecisionSource, MetaLlmVerdict, Surface,
};
pub use desk::ApprovalDesk;
pub use service::{
    new_case_id, ApprovalConfig, ApprovalService, ApproverScope, CaseFilter, History, NewCase, Reviewer,
};

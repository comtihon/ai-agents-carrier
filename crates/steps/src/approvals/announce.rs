//! Chat messages about cases. Deliberately without data values: a channel has
//! a wider audience than the data source. They say what changes, how much and
//! which rows by number; inputs, targets and the sample stay in the UI.

use carrier_core::{json, Value};

use super::case::{Advice, ApprovalCase, CaseStatus, ChangeKind};
use crate::notify::{button, truncate, BLOCK_TEXT_LIMIT};

/// Button ids the chat callback route dispatches on; the value is the case id.
pub const APPROVE: &str = "ds_approval_approve";
pub const REJECT: &str = "ds_approval_reject";
pub const VETO: &str = "ds_approval_veto";

pub fn message(case: &ApprovalCase) -> Value {
    let write = case.change_kind == ChangeKind::Write;
    let subject = if write { "Spreadsheet write" } else { "Data deletion" };
    let autonomous = case.meta_llm.as_ref().is_some_and(|verdict| verdict.autonomous);
    let (state, prefix) = match (case.status, autonomous) {
        (CaseStatus::Pending, _) => ("awaiting approval", "Approval needed"),
        (CaseStatus::Approved, true) => ("auto-approved", "Auto-approved"),
        (CaseStatus::Rejected, true) => ("auto-rejected", "Auto-rejected"),
        _ => ("confirmed", if write { "Write confirmed" } else { "Deletion confirmed" }),
    };
    let section = |text: String| json!({ "type": "section", "text": { "type": "mrkdwn", "text": text } });
    let mut blocks = vec![
        section(format!("*{subject} {state}* — `{}`", case.count())),
        json!({ "type": "section", "fields": facts(case) }),
    ];
    blocks.extend(advice(case).map(section));
    match case.status {
        CaseStatus::Pending => blocks.push(json!({ "type": "actions", "elements": [
            button(APPROVE, "Approve", "primary", &case.id),
            button(REJECT, "Reject", "danger", &case.id),
        ] })),
        CaseStatus::Approved if case.veto_deadline.is_some() => {
            let label = if write { "Cancel this write" } else { "Cancel this deletion" };
            blocks.push(json!({ "type": "actions", "elements": [button(VETO, label, "danger", &case.id)] }));
        }
        _ if autonomous => {}
        _ => {
            let who = if case.decided_by_name.is_empty() { "someone" } else { &case.decided_by_name };
            blocks.push(section(format!("Confirmed by {who} in the data source editor.")));
        }
    }
    let (source, operation, method) = (case.source_label(), &case.operation, &case.method);
    let text = format!("{prefix}: {source}.{operation} [{method}] affecting {}", case.count());
    json!({ "text": text, "blocks": blocks })
}

fn facts(case: &ApprovalCase) -> Vec<Value> {
    let workflow = [&*case.workflow_name, &case.workflow_id, "—"].into_iter().find(|w| !w.is_empty());
    let mut facts = vec![
        format!("*Workflow*\n{}", workflow.unwrap_or_default()),
        format!("*Operation*\n{} · `{}`", case.source_label(), case.operation),
    ];
    if !case.affected_rows_label.is_empty() {
        facts.push(format!("*Rows*\n{}", case.affected_rows_label));
    }
    // Whether a model wrote the code behind the values: provenance, not data.
    if let Some(origin) = case.details.get("Values from").and_then(Value::as_str).filter(|o| !o.is_empty()) {
        facts.push(format!("*Values from*\n{}", truncate(origin, 300)));
    }
    facts.into_iter().map(|text| json!({ "type": "mrkdwn", "text": text })).collect()
}

fn advice(case: &ApprovalCase) -> Option<String> {
    let verdict = case.meta_llm.as_ref()?;
    let label = match verdict.decision {
        Advice::Approve => "would approve",
        Advice::Reject => "would reject",
        Advice::Abstain => return None,
    };
    let reason = if verdict.reason.is_empty() { "no reason given" } else { &verdict.reason };
    let weight = match (verdict.autonomous, case.status) {
        (true, CaseStatus::Approved) => "This is the decision; cancel below to stop it.",
        (true, _) => "This is the decision.",
        (false, _) => "Advisory only — you decide.",
    };
    let basis = format!("_Based on {} prior decision(s) on this operation. {weight}_", verdict.history_size);
    Some(truncate(&format!("*Meta-LLM {label}* — {reason}\n{basis}"), BLOCK_TEXT_LIMIT))
}

/// The reply in the case's thread once it is decided.
pub fn outcome(case: &ApprovalCase) -> String {
    let icon = match case.status {
        CaseStatus::Approved => "✅",
        CaseStatus::Rejected => "🚫",
        CaseStatus::Cancelled => "🛑",
        CaseStatus::Expired => "⌛",
        CaseStatus::Pending => "•",
    };
    let who = [&*case.vetoed_by, &case.decided_by_name, "unknown"].into_iter().find(|w| !w.is_empty());
    let mut status = case.status.as_str().to_owned();
    status[..1].make_ascii_uppercase();
    let reason = if case.reason.is_empty() { String::new() } else { format!(" — {}", case.reason) };
    format!("{icon} {status} by {}{reason}", who.unwrap_or_default())
}

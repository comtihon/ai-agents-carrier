//! What the meta-LLM is asked about a case, and how its answer is read.

use carrier_core::Value;

use super::case::{Advice, ApprovalCase, CaseStatus, ChangeKind, DecisionSource};

/// The unbroken row of identical decisions at the head of `history`, newest
/// first. Only people count: a model reading its own decisions back as
/// evidence would turn one early mistake into a standing policy.
pub fn streak(history: &[ApprovalCase]) -> (Option<CaseStatus>, usize) {
    let decided = history.iter().take_while(|case| {
        case.decision_source != Some(DecisionSource::MetaLlm)
            && matches!(case.status, CaseStatus::Approved | CaseStatus::Rejected)
    });
    let first = history.first().map(|case| case.status);
    let length = decided.take_while(|case| Some(case.status) == first).count();
    (first.filter(|_| length > 0), length)
}

pub fn prompt(case: &ApprovalCase, history: &[ApprovalCase], autonomous: bool) -> String {
    // Asked about the wrong kind of change, a model judges the wrong risk.
    let write = case.change_kind == ChangeKind::Write;
    let (what, unit, changes, differs) = if write {
        ("write", "Cells", "Changes", "different cells, different values, a much larger cell count")
    } else {
        ("deletion", "Rows", "Targets", "a much larger row count, different inputs, a different target set")
    };
    let role = if autonomous {
        format!(
            "You are deciding, on your own authority, whether this {what} runs. A long unbroken streak of identical \
             human decisions on this exact operation has earned you that authority — so follow the streak unless this \
             case is materially different from the ones in it ({differs})."
        )
    } else {
        "You are advising a human reviewer. They decide; you only recommend, and your recommendation is shown next to \
         the buttons."
            .to_owned()
    };
    let sample = case.affected_sample.iter().take(10).map(plain).collect::<Vec<_>>().join(", ");
    let sample = if sample.is_empty() { "(none captured)" } else { &sample };
    let context: String = case.details.iter().map(|(label, value)| format!("{label}: {}\n", plain(value))).collect();
    let workflow = [&*case.workflow_name, &case.workflow_id, "(none)"].into_iter().find(|w| !w.is_empty());
    let inputs: String = Value::Object(case.params.clone()).to_string().chars().take(1500).collect();
    format!(
        "A workflow is about to run a destructive data-source operation.\n\n{role}\n\nCURRENT CASE\n{context}\
         Workflow: {workflow}\nData source: {source}\nOperation: {operation} [{method}]\nEndpoint: {endpoint}\n\
         {unit} affected: {rows}\n{changes} (sample): {sample}\nInputs: {inputs}\n\n\
         PRIOR DECISIONS on this workflow + data source + operation (newest first):\n{decisions}\n\n\
         Weigh how closely this case matches the prior ones. A row count far outside the range of the history is a \
         reason to reject even when every prior case was approved.\n\
         Your REASON is posted to a Slack channel, which is a wider audience than the people who can already see this \
         data. Describe the SHAPE of the case -- counts, the operation, how it compares to the history -- and do NOT \
         quote or paraphrase any value from the sample, the inputs or the endpoint above. Say \"12 rows, in line with \
         the last 8 approvals\", never \"deleting the contact for <name>\".\n\
         Respond with ONLY:\nDECISION: APPROVE or DECISION: REJECT\nREASON: <one line>",
        workflow = workflow.unwrap_or_default(),
        source = case.source_label(),
        operation = case.operation,
        method = case.method,
        endpoint = case.endpoint,
        rows = case.affected_rows,
        decisions = history.iter().map(history_line).collect::<Vec<_>>().join("\n"),
    )
}

fn history_line(case: &ApprovalCase) -> String {
    let who = if case.decided_by_name.is_empty() { "unknown" } else { &case.decided_by_name };
    let via = serde_json::to_value(case.decision_source).ok();
    let via = via.as_ref().and_then(Value::as_str).unwrap_or("?");
    let reason = if case.reason.is_empty() { String::new() } else { format!(" — {}", case.reason) };
    format!("- {} ({} rows, by {who} via {via}){reason}", case.status.as_str().to_uppercase(), case.affected_rows)
}

fn plain(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_owned)
}

/// Read the answer; anything that is not clearly a decision abstains.
pub fn parse(answer: &str) -> (Advice, String) {
    let (mut decision, mut reason) = (Advice::Abstain, String::new());
    for line in answer.lines() {
        let Some((label, text)) = line.trim().split_once(':') else { continue };
        let text = text.trim();
        if label.eq_ignore_ascii_case("decision") {
            let word = text.to_uppercase();
            if word.starts_with("APPROVE") {
                decision = Advice::Approve;
            } else if word.starts_with("REJECT") {
                decision = Advice::Reject;
            }
        } else if label.eq_ignore_ascii_case("reason") {
            reason = text.to_owned();
        }
    }
    (decision, reason)
}

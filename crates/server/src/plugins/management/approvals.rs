//! Destructive calls that wait for a decision, for whoever is to decide.

use carrier_core::model::Permission;
use carrier_core::{json, Value};
use carrier_expr::python_str;
use carrier_steps::approvals::{ApprovalCase, CaseFilter, CaseStatus, MetaLlmVerdict};
use serde::Deserialize;

use super::resolve::or;
use super::runs::{compact, cut};
use super::tool::{iso, say, worded, Ctx, Outcome, Tool};
use crate::routes::approvals::{case_for, visible};

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("list_pending_approvals", Permission::Read, list),
        Tool::new("get_approval", Permission::Read, get),
    ]
}

/// More than this waiting is an answer in itself.
const MOST_CASES: i64 = 50;
/// Characters shown of one value of a case.
const VALUE_CHARS: usize = 400;
const SAMPLE_ROWS: usize = 10;

fn check_enabled(ctx: &Ctx) -> Outcome<()> {
    if ctx.app.settings.approvals.enabled {
        return Ok(());
    }
    say("Approvals are unavailable: this backend has no approval store configured, so destructive operations run ungated.")
}

fn word(value: impl serde::Serialize) -> String {
    json!(value).as_str().unwrap_or_default().to_owned()
}

fn confidence(verdict: &MetaLlmVerdict) -> Option<String> {
    verdict.confidence.map(|confidence| format!("confidence {confidence:.2}"))
}

fn line(case: &ApprovalCase) -> String {
    let verdict = case.meta_llm.as_ref().map(|verdict| {
        let confidence = confidence(verdict).map(|text| format!(", {text}")).unwrap_or_default();
        let autonomous = if verdict.autonomous { " (autonomous)" } else { "" };
        format!(" — meta-LLM: {}{confidence}{autonomous}", word(verdict.decision))
    });
    let workflow = or(&case.workflow_name, &case.workflow_id);
    let workflow = if workflow.is_empty() { String::new() } else { format!(", workflow '{workflow}'") };
    let run = if case.run_id.is_empty() { String::new() } else { format!(", run {}", case.run_id) };
    format!(
        "- **{}** [{}] {} via {}.{} [{}] — {} row(s){workflow}{run}, opened {}{}",
        case.id,
        case.status.as_str(),
        word(case.change_kind),
        case.source_label(),
        case.operation,
        case.method,
        case.affected_rows,
        iso(case.created_at),
        verdict.unwrap_or_default(),
    )
}

#[derive(Deserialize)]
struct List {
    limit: i64,
}

async fn list(ctx: Ctx, args: List) -> Outcome {
    check_enabled(&ctx)?;
    let filter = CaseFilter { status: Some(CaseStatus::Pending), ..visible(&ctx.app, &ctx.caller).await? };
    let limit = usize::try_from(args.limit.clamp(1, MOST_CASES)).unwrap_or(1);
    let (cases, _) = ctx.app.approvals.list(&filter, limit, 0).await?;
    if cases.is_empty() {
        return say("No approvals are waiting.");
    }
    let mut lines = vec![format!("{} approval(s) waiting:", cases.len())];
    lines.extend(cases.iter().map(line));
    lines.push("Call get_approval with an id before approving or rejecting it.".into());
    Ok(lines.join("\n"))
}

#[derive(Deserialize)]
struct Get {
    case_id: String,
}

async fn get(ctx: Ctx, args: Get) -> Outcome {
    check_enabled(&ctx)?;
    let missing = |_| format!("Approval case '{}' not found.", args.case_id);
    let case = worded(case_for(&ctx.app, &ctx.caller, &args.case_id).await, missing)?;
    let mut parts = vec![
        format!("Case: {}", case.id),
        format!("Status: {}", case.status.as_str()),
        format!("Change kind: {}", word(case.change_kind)),
        format!("Data source: {}", case.source_label()),
        format!("Operation: {} [{}]", case.operation, case.method),
        format!("Affected rows: {}", case.affected_rows),
        format!("Surface: {}", word(case.surface)),
        format!("Opened: {}", iso(case.created_at)),
    ];
    let workflow = or(&case.workflow_name, &case.workflow_id);
    if !workflow.is_empty() {
        parts.push(format!("Workflow: {workflow}"));
    }
    if !case.run_id.is_empty() {
        let step = case.step_id.as_ref().filter(|id| !id.is_empty()).map(|id| format!(" step '{id}'"));
        parts.push(format!("Run: {}{}", case.run_id, step.unwrap_or_default()));
    }
    if !case.endpoint.is_empty() {
        parts.push(format!("Endpoint: {}", case.endpoint));
    }
    details(&case, &mut parts);
    verdict(&case, &mut parts);
    Ok(parts.join("\n"))
}

fn clip(text: &str) -> String {
    cut(text, VALUE_CHARS)
}

/// What the call would change. `details` comes before the sample: it says
/// whether generated code made these values.
fn details(case: &ApprovalCase, parts: &mut Vec<String>) {
    if !case.details.is_empty() {
        parts.push("Details:".into());
        parts.extend(case.details.iter().map(|(key, value)| format!("  {key}: {}", clip(&python_str(value)))));
    }
    if !case.targets.is_empty() {
        parts.push(format!("Targets: {}", clip(&case.targets.join(", "))));
    }
    if !case.params.is_empty() {
        parts.push("Params:".into());
        parts.extend(case.params.iter().map(|(key, value)| format!("  {key}: {}", clip(&compact(value)))));
    }
    if !case.affected_sample.is_empty() {
        let shown = &case.affected_sample[..case.affected_sample.len().min(SAMPLE_ROWS)];
        parts.push(format!("Affected sample ({} of {}):", shown.len(), case.affected_sample.len()));
        let entry = |entry: &Value| entry.as_str().map_or_else(|| compact(entry), str::to_owned);
        parts.extend(shown.iter().map(|row| format!("  {}", clip(&entry(row)))));
    }
}

fn verdict(case: &ApprovalCase, parts: &mut Vec<String>) {
    if let Some(verdict) = &case.meta_llm {
        let confidence = confidence(verdict).map(|text| format!(" ({text})")).unwrap_or_default();
        let autonomous = if verdict.autonomous {
            " — AUTONOMOUS: it decided on its own and the run is holding for the veto window"
        } else {
            ""
        };
        parts.push(format!("Meta-LLM verdict: {}{confidence}{autonomous}", word(verdict.decision)));
        if !verdict.reason.is_empty() {
            parts.push(format!("  reason: {}", clip(&verdict.reason)));
        }
        if !verdict.model.is_empty() {
            parts.push(format!("  model: {}, history seen: {}", verdict.model, verdict.history_size));
        }
    }
    if let Some(deadline) = case.veto_deadline {
        parts.push(format!("Veto deadline: {}", iso(deadline)));
    }
    if let Some(decided) = case.decided_at {
        let source = case.decision_source.map(word).unwrap_or_default();
        let by = or(&case.decided_by_name, or(&source, "unknown"));
        let reason = if case.reason.is_empty() { String::new() } else { format!(" — {}", clip(&case.reason)) };
        parts.push(format!("Decided: {} by {by}{reason}", iso(decided)));
    }
}

//! Generated code of sheet bindings. Who may store code is decided by the
//! data source service, for every surface alike.

use std::collections::BTreeMap;

use carrier_core::model::Permission;
use carrier_core::{Error, Object, Result, Value};
use carrier_datasources::model::SheetBinding;
use carrier_datasources::service::{CompileReply, CompileRequest, ComputeStatus, LifecycleReply};
use carrier_expr::python_str;
use serde::Deserialize;

use super::bindings::binding;
use super::resolve::or;
use super::sources;
use super::tool::{parsed_object, say, spelled, Ctx, Outcome, Stop, Tool};
use crate::plugins::python_json::dumps_unicode;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("compile_sheet_binding_code", Permission::Write, compile),
        Tool::new("get_sheet_binding_code", Permission::Read, get),
        Tool::new("edit_sheet_binding_code", Permission::Write, edit),
        Tool::new("activate_sheet_binding_code", Permission::Write, activate),
        Tool::new("retest_sheet_binding_code", Permission::Write, retest),
        Tool::new("mark_sheet_binding_stale", Permission::Write, mark_stale),
    ]
}

const OUTPUT_CHARS: usize = 1500;

/// Whether a binding runs code a model wrote, and in which state that is.
pub fn tier_line(binding: &SheetBinding) -> String {
    let status = ComputeStatus::of(binding);
    let Some(code) = status.code.as_ref().filter(|_| status.generated) else {
        return "tier 1: mapped declaratively, deterministic, no code.".into();
    };
    let verified = match code.golden.as_ref().and_then(|golden| golden.verified_days_ago) {
        Some(days) => format!("last verified {days:.1}d ago"),
        None => "never verified".into(),
    };
    let mut flags = String::new();
    if !code.activated {
        flags.push_str("; NOT ACTIVATED (compiled but switched off)");
    }
    if code.stale {
        flags.push_str(&format!("; STALE ({})", code.stale_reason));
    }
    if status.edited_by_human {
        flags.push_str("; edited by hand — will not be regenerated");
    }
    format!(
        "tier 2: GENERATED CODE ({}, model {}), {verified}{flags}. Instruction: {}",
        code.script_id,
        or(status.model_id.as_deref().unwrap_or_default(), "unknown"),
        or(status.instruction.as_deref().unwrap_or_default(), "(none)"),
    )
}

/// Every refusal is an answer; what is broken is not.
fn refused(error: Error) -> Stop {
    match error {
        Error::Forbidden(why) => Stop::Say(format!("Not permitted: {why}")),
        broken @ (Error::Internal(_) | Error::Unavailable(_)) => Stop::Failed(broken),
        refusal => Stop::Say(format!("Refused: {refusal}")),
    }
}

/// The parts of a reply that are shown.
struct Shown<'a> {
    binding: &'a str,
    status: &'a str,
    compute: &'a ComputeStatus,
    rationale: &'a str,
    output: Option<&'a Value>,
    code: Option<&'a str>,
}

fn rendered(shown: &Shown) -> String {
    let mut lines = vec![format!("Binding '{}': {}.", shown.binding, shown.status)];
    let mut active = false;
    if let Some(code) = &shown.compute.code {
        active = code.activated;
        lines.push(format!(
            "script {} (hash {}), activated={}, stale={}, edited_by_human={}",
            code.script_id,
            code.content_hash,
            spelled(code.activated),
            spelled(code.stale),
            spelled(shown.compute.edited_by_human)
        ));
    }
    if !shown.rationale.is_empty() {
        lines.push(format!("Rationale: {}", shown.rationale));
    }
    if let Some(output) = shown.output {
        let output: String = dumps_unicode(output).chars().take(OUTPUT_CHARS).collect();
        lines.push(format!("Output on the verification rows: {output}"));
    }
    if let Some(code) = shown.code.filter(|code| !code.is_empty()) {
        lines.push(format!("Code:\n{code}"));
    }
    if shown.status == "ok" && !active {
        lines.push(
            "It is NOT running yet. Review the code and the output above, then call activate_sheet_binding_code to \
             switch it on."
                .into(),
        );
    }
    lines.join("\n")
}

fn lifecycle(result: Result<LifecycleReply>) -> Outcome {
    Ok(match result.map_err(refused)? {
        LifecycleReply::Ok { binding, compute, code, output } => rendered(&Shown {
            binding: &binding,
            status: "ok",
            compute: &compute,
            rationale: "",
            output: output.as_ref(),
            code: code.as_deref(),
        }),
        LifecycleReply::Stale { binding, error, .. } => {
            format!("Binding '{binding}' is now STALE and switched off: {error}")
        }
    })
}

#[derive(Deserialize)]
struct Compile {
    name: String,
    instruction: String,
    answers_json: String,
    force: bool,
    source_id: String,
}

async fn compile(ctx: Ctx, args: Compile) -> Outcome {
    let source = sources::resolve(&ctx, &args.source_id).await?;
    let answers = parsed_object("answers_json", &args.answers_json)?.unwrap_or_default();
    let answers: BTreeMap<String, String> = answers.iter().map(|(q, a)| (q.clone(), python_str(a))).collect();
    let request = CompileRequest {
        instruction: Some(args.instruction).filter(|text| !text.is_empty()),
        answers,
        force: args.force,
        params: Object::new(),
    };
    let reply = ctx.app.sources.compile(&ctx.caller, &source.id, &args.name, request).await.map_err(refused)?;
    Ok(match reply {
        CompileReply::Needs { binding, needs, .. } => {
            let mut lines = vec![format!(
                "Binding '{binding}': the instruction is ambiguous about the data, so nothing was generated. Answer \
                 these and call compile again with the answers (the exact question text is the key):"
            )];
            for need in needs {
                lines.push(format!("- {}\n  options: {}", need.question, or(&need.options.join(", "), "(free text)")));
            }
            lines.join("\n")
        }
        CompileReply::Cached { binding, compute, code, .. } => rendered(&Shown {
            binding: &binding,
            status: "cached",
            compute: &compute,
            rationale: "",
            output: None,
            code: Some(&code),
        }),
        CompileReply::Ok { binding, compute, code, rationale, output, .. } => rendered(&Shown {
            binding: &binding,
            status: "ok",
            compute: &compute,
            rationale: &rationale,
            output: Some(&output),
            code: Some(&code),
        }),
        CompileReply::Error { binding, error, attempts, .. } => format!(
            "Binding '{binding}': compilation failed after {attempts} attempt(s). The last checker rejection \
             was:\n{error}"
        ),
    })
}

#[derive(Deserialize)]
struct Which {
    name: String,
    source_id: String,
}

async fn get(ctx: Ctx, args: Which) -> Outcome {
    let source = sources::resolve(&ctx, &args.source_id).await?;
    let binding = binding(&source, &args.name)?;
    let Some(compute) = &binding.compute else {
        return say(format!(
            "Binding '{}' is a tier-1 binding: mapped declaratively, deterministic, no code. There is nothing to \
             review.",
            args.name
        ));
    };
    let view = ctx.app.sources.code(&ctx.caller, &source.id, &args.name).await.map_err(refused)?;
    let fixture = match &view.golden {
        Some(golden) => format!("{} row(s), output hash {}", golden.input_rows.len(), golden.output_hash),
        None => "none".into(),
    };
    Ok([
        tier_line(binding),
        format!("Signature: {}", view.signature),
        format!("Golden fixture: {fixture}"),
        format!("Output shape: {}", compute.output_shape.as_str()),
        "Code:".into(),
        view.code,
    ]
    .join("\n"))
}

#[derive(Deserialize)]
struct Edit {
    name: String,
    code: String,
    source_id: String,
}

async fn edit(ctx: Ctx, args: Edit) -> Outcome {
    let id = sources::resolve(&ctx, &args.source_id).await?.id;
    lifecycle(ctx.app.sources.edit_code(&ctx.caller, &id, &args.name, &args.code, &Object::new()).await)
}

async fn activate(ctx: Ctx, args: Which) -> Outcome {
    let id = sources::resolve(&ctx, &args.source_id).await?.id;
    lifecycle(ctx.app.sources.activate(&ctx.caller, &id, &args.name).await)
}

async fn retest(ctx: Ctx, args: Which) -> Outcome {
    let id = sources::resolve(&ctx, &args.source_id).await?.id;
    lifecycle(ctx.app.sources.retest(&ctx.caller, &id, &args.name).await)
}

#[derive(Deserialize)]
struct MarkStale {
    name: String,
    reason: String,
    source_id: String,
}

async fn mark_stale(ctx: Ctx, args: MarkStale) -> Outcome {
    let id = sources::resolve(&ctx, &args.source_id).await?.id;
    lifecycle(ctx.app.sources.mark_stale(&ctx.caller, &id, &args.name, &args.reason).await)
}

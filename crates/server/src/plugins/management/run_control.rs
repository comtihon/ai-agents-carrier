//! Runs: stop, repeat, decide.

use axum::http::StatusCode;
use carrier_core::interrupt::Decision;
use carrier_core::model::{Permission, Run};
use carrier_core::Result;
use serde::Deserialize;

use super::tool::{parsed_object, say, Ctx, Outcome, Stop, Tool};
use crate::app::reviewer;
use crate::http::status_of;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("terminate_run", Permission::Write, terminate),
        Tool::new("retry_run", Permission::Write, retry),
        Tool::new("restart_from_step", Permission::Write, restart),
        Tool::new("approve_run", Permission::Write, approve),
        Tool::new("reject_run", Permission::Write, reject),
    ]
}

/// A refusal with its status, by which callers tell a run that is gone from
/// one that is in the wrong state.
fn accepted(result: Result<Run>) -> Outcome<Run> {
    result.map_err(|error| match status_of(&error) {
        status if status == StatusCode::INTERNAL_SERVER_ERROR => Stop::Failed(error),
        status => Stop::Say(format!("Error ({}): {error}", status.as_u16())),
    })
}

#[derive(Deserialize)]
struct Which {
    run_id: String,
}

async fn terminate(ctx: Ctx, args: Which) -> Outcome {
    let run = accepted(ctx.app.runs.terminate(&ctx.caller, &args.run_id).await)?;
    Ok(format!("Run {} terminated and marked failed.", run.id))
}

/// The assistant has tools of its own for the work it starts in the chat, which
/// keep to the rules of that.
async fn not_chat_work(ctx: &Ctx, run_id: &str, instead: &str) -> Outcome<()> {
    let run = accepted(ctx.app.runs.get(&ctx.caller, run_id).await)?;
    if run.is_chat_work() {
        return say(format!("Error (403): run {run_id} is work of a chat. {instead}"));
    }
    Ok(())
}

const STARTED_BY_USER: &str =
    "Only the user can start it again, on the page of the run; in the chat new work can go on with it.";
const DECIDED_BY_USER: &str =
    "Only the user can approve it, in the chat or on the page of the run. What they answered to a question, or that they \
     refuse, is passed on with answer_work, in the chat it belongs to.";

async fn retry(ctx: Ctx, args: Which) -> Outcome {
    not_chat_work(&ctx, &args.run_id, STARTED_BY_USER).await?;
    let run = accepted(ctx.app.runs.retry(&ctx.caller, &args.run_id).await)?;
    Ok(format!("Run {} retrying from the last completed step.", run.id))
}

#[derive(Deserialize)]
struct Restart {
    run_id: String,
    step_id: String,
}

async fn restart(ctx: Ctx, args: Restart) -> Outcome {
    if args.step_id.is_empty() {
        return say("Error (422): step_id must name a step of the workflow");
    }
    not_chat_work(&ctx, &args.run_id, STARTED_BY_USER).await?;
    let run = accepted(ctx.app.runs.restart_from(&ctx.caller, &args.run_id, &args.step_id).await)?;
    Ok(format!("Run {} restarting from step '{}'.", run.id, args.step_id))
}

/// By whoever signed in, else by the surface the decision came through.
fn decision(ctx: &Ctx) -> Decision {
    let (source, name) = ctx.surface.approver();
    let by = reviewer(&ctx.caller);
    let known = |text: String| Some(text).filter(|text| !text.is_empty());
    Decision {
        approver_name: known(by.name).or_else(|| Some(name.into())),
        approver_id: known(by.id),
        approver_source: Some(source.into()),
        // Agents decide through these tools, also with the token of the person
        // they work for. On the REST API that token counts: see `Decision::verified`.
        verified: false,
        ..Decision::default()
    }
}

#[derive(Deserialize)]
struct Approve {
    run_id: String,
    corrections_json: String,
}

async fn approve(ctx: Ctx, args: Approve) -> Outcome {
    let corrections = parsed_object("corrections_json", &args.corrections_json)?.unwrap_or_default();
    not_chat_work(&ctx, &args.run_id, DECIDED_BY_USER).await?;
    let decision = Decision { corrections, ..decision(&ctx) };
    let run = accepted(ctx.app.runs.approve(&ctx.caller, &args.run_id, decision).await)?;
    Ok(format!("Run {} approved; resuming.", run.id))
}

#[derive(Deserialize)]
struct Reject {
    run_id: String,
    reason: String,
}

async fn reject(ctx: Ctx, args: Reject) -> Outcome {
    not_chat_work(&ctx, &args.run_id, DECIDED_BY_USER).await?;
    let decision = Decision { reason: Some(args.reason).filter(|reason| !reason.is_empty()), ..decision(&ctx) };
    let run = accepted(ctx.app.runs.reject(&ctx.caller, &args.run_id, decision).await)?;
    Ok(format!("Run {} rejected.", run.id))
}

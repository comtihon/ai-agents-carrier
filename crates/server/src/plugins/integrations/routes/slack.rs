//! What people do in Slack: press a button, or answer in a thread.
//!
//! Slack gives up after three seconds, so the answer goes out first and the
//! run goes on in the background.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::extract::Request;
use axum::http::Method;
use axum::Json as Body;
use carrier_auth::approvals::can_approve;
use carrier_core::interrupt::{Decision, Resume};
use carrier_core::model::{Caller, Run};
use carrier_core::ports::{Messaging, RunResumer};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_integrations::slack::{parse_answers, Click, ClickAction, SlackEvent};
use carrier_steps::approvals::{DecisionSource, Reviewer};
use chrono::Utc;

use super::{verified, Delivery};
use crate::app::Services;
use crate::http::{Admitted, ApiError, Proof, Routes};

/// State entry with the thread a run asked its questions in.
const THREAD: &str = "_slack_ask_context_ts";
const SOURCE: &str = "slack";

pub(super) fn routes() -> Routes {
    Routes::default().open(Method::POST, "/callbacks/slack/interactive", interactive).open(
        Method::POST,
        "/callbacks/slack/events",
        events,
    )
}

async fn receive(request: Request) -> Result<(Delivery, Proof), ApiError> {
    let delivery = Delivery::read(request).await?;
    let (sent, signature) = (delivery.header("x-slack-request-timestamp"), delivery.header("x-slack-signature"));
    let checked = delivery.parts.slack.verify(&delivery.body, sent, signature, Utc::now().timestamp());
    let proof = verified(checked.is_ok());
    checked?;
    Ok((delivery, proof.ok_or_else(|| Error::Forbidden("Invalid Slack signature".into()))?))
}

async fn interactive(app: Arc<Services>, request: Request) -> Result<Admitted, ApiError> {
    let (delivery, proof) = receive(request).await?;
    let Some(click) = delivery.parts.slack.click(&delivery.body)? else {
        return Ok(proof.admit(Body(json!({}))));
    };
    let response = click.response();
    let chat = delivery.parts.chat.clone();
    let signed = delivery.parts.slack.is_signed();
    tokio::spawn(async move {
        let checked = check_approver(&app, chat.as_deref(), &click).await;
        let thread = chat.filter(|_| !click.channel.is_empty() && !click.message_ts.is_empty());
        let step = match checked {
            Ok(step) => step,
            Err(error) => {
                tracing::warn!(target = click.target, %error, "a decision made in Slack was refused");
                return refuse(thread.as_deref(), &click, &error).await;
            }
        };
        // First: the run may work for hours before it pauses again.
        if let Some(chat) = &thread {
            tell(&**chat, &click).await;
        }
        if let Err(error) = decide(&app, click.clone(), step, signed).await {
            tracing::warn!(target = click.target, %error, "a decision made in Slack had no effect");
            refuse(thread.as_deref(), &click, &error).await;
        }
    });
    Ok(proof.admit(Body(response)))
}

/// Whether whoever clicked may decide this. While nobody is limited everybody
/// in the channel may; afterwards, and to approve what needs a login, it takes a user of carrier with the same
/// email. Answers with the step of the run they were checked for: the click is
/// carried out as carrier itself, so it must not decide another one.
async fn check_approver(app: &Services, chat: Option<&dyn Messaging>, click: &Click) -> Result<Option<String>> {
    if !app.directory.limits_approvals().await? && !needs_login(app, click).await? {
        return Ok(None);
    }
    let email = match chat {
        Some(chat) => chat.email_of(&click.user_id).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "Slack did not tell who made a decision; the app needs users:read.email");
            None
        }),
        None => None,
    };
    let person = match email {
        Some(email) => app.directory.by_email(&email).await?,
        None => None,
    };
    let Some(subject) = person else {
        return Err(Error::Forbidden("Carrier does not know you by your Slack email; answer in carrier".into()));
    };
    let person = Caller::User { subject, permissions: BTreeSet::new() };
    let (theirs, step) = match click.action {
        ClickAction::Approve | ClickAction::Reject => {
            let open = match app.run_store.get(&click.target).await? {
                Some(run) => app.runs.open_decision(&person, &run).await?,
                None => None,
            };
            // What the run may ask next is not checked, so it is not theirs.
            let open = open.ok_or_else(|| Error::Conflict("Nothing waits for this decision any more".into()))?;
            (open.theirs, Some(open.step))
        }
        ClickAction::CaseApprove | ClickAction::CaseReject | ClickAction::CaseVeto => {
            let theirs = match app.approvals.get(&click.target).await? {
                Some(case) => {
                    let workflow = app.stored_workflows.get(&case.workflow_id).await?;
                    can_approve(&person, workflow.as_ref().map(|w| &w.ownership), &case.approvers)
                }
                None => true,
            };
            (theirs, None)
        }
    };
    if theirs {
        return Ok(step);
    }
    Err(Error::Forbidden("You may not decide this approval".into()))
}

async fn needs_login(app: &Services, click: &Click) -> Result<bool> {
    if click.action != ClickAction::Approve {
        return Ok(false);
    }
    let Some(run) = app.run_store.get(&click.target).await? else { return Ok(false) };
    Ok(app.runs.open_decision(&Caller::System, &run).await?.is_some_and(|open| open.needs_login))
}

async fn refuse(chat: Option<&dyn Messaging>, click: &Click, error: &Error) {
    let Some(chat) = chat else { return };
    let text = json!({ "text": format!("<@{}> {error}", click.user_id) });
    if let Err(error) = chat.post(&click.channel, Some(&click.message_ts), text).await {
        tracing::warn!(%error, "a refusal could not be noted in its Slack thread");
    }
}

async fn tell(chat: &dyn Messaging, click: &Click) {
    let text = json!({ "text": click.notice() });
    if let Err(error) = chat.post(&click.channel, Some(&click.message_ts), text).await {
        tracing::warn!(%error, "a decision could not be noted in its Slack thread");
    }
}

/// `step`: the only one of the run it may decide, if its rights were checked.
async fn decide(app: &Services, click: Click, step: Option<String>, signed: bool) -> Result<()> {
    let Click { action, target, request, user_name, user_id, .. } = click;
    let filled = |text: &str| Some(text.to_owned()).filter(|text| !text.is_empty());
    let decision = Decision {
        approved: action == ClickAction::Approve,
        approver_name: filled(&user_name),
        approver_id: filled(&user_id),
        approver_source: Some(SOURCE.into()),
        // With a step their email was looked up.
        verified: signed && step.is_some(),
        request,
        ..Decision::default()
    };
    if let Some(step) = step {
        return app.runs.decide_at(&Caller::System, &target, &step, decision).await.map(drop);
    }
    match action {
        ClickAction::Approve => app.runs.approve(&Caller::System, &target, decision).await.map(drop),
        ClickAction::Reject => app.runs.reject(&Caller::System, &target, decision).await.map(drop),
        ClickAction::CaseApprove | ClickAction::CaseReject => {
            let by = Reviewer { name: user_name, id: user_id, source: DecisionSource::Slack };
            app.desk.answer(&target, action == ClickAction::CaseApprove, by, "").await.map(drop)
        }
        ClickAction::CaseVeto => match app.desk.veto(&target, &user_name).await? {
            Some(_) => Ok(()),
            None => Err(Error::Conflict("its veto window is closed".into())),
        },
    }
}

async fn events(app: Arc<Services>, request: Request) -> Result<Admitted, ApiError> {
    let (delivery, proof) = receive(request).await?;
    match delivery.parts.slack.event(&delivery.body)? {
        SlackEvent::Challenge(challenge) => return Ok(proof.admit(Body(json!({ "challenge": challenge })))),
        SlackEvent::Ignored => {}
        SlackEvent::Reply { thread_ts, text } => {
            if let Some(run) = app.run_store.find_waiting_by_state(THREAD, &thread_ts.into()).await? {
                let resumer = Arc::clone(&app.runs);
                tokio::spawn(async move { reply(&*resumer, &run, &text).await });
            }
        }
    }
    Ok(proof.admit(Body(json!({}))))
}

/// A second reply, or Slack's repetition of the first, finds nothing waiting.
async fn reply(runs: &dyn RunResumer, run: &Run, text: &str) {
    let answers = parse_answers(text, questions(run)).into_iter().map(|(at, answer)| (at, answer.into()));
    let answers = Resume::Answers { answers: Object::from_iter(answers) };
    match runs.resume(&run.id, None, answers).await {
        Ok(()) => tracing::info!(run = run.id, "questions were answered in Slack"),
        Err(error) => tracing::warn!(run = run.id, %error, "an answer in Slack had no effect"),
    }
}

/// How many the run is waiting to have answered.
fn questions(run: &Run) -> usize {
    let interrupts = run.step_outputs.get("__interrupt__").and_then(Value::as_array);
    let mut asked = interrupts.into_iter().flatten().filter_map(|i| i["value"]["questions"].as_array());
    asked.next().map_or(1, |questions| questions.len().max(1))
}

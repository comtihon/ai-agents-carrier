//! What people do in Slack: press a button, or answer in a thread.
//!
//! Slack gives up after three seconds, so the answer goes out first and the
//! run goes on in the background.

use std::sync::Arc;

use axum::extract::Request;
use axum::http::Method;
use axum::Json as Body;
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
    tokio::spawn(async move {
        // First: the run may work for hours before it pauses again.
        if let Some(chat) = chat.filter(|_| !click.channel.is_empty() && !click.message_ts.is_empty()) {
            tell(&*chat, &click).await;
        }
        let target = click.target.clone();
        if let Err(error) = decide(&app, click).await {
            tracing::warn!(target, %error, "a decision made in Slack had no effect");
        }
    });
    Ok(proof.admit(Body(response)))
}

async fn tell(chat: &dyn Messaging, click: &Click) {
    let text = json!({ "text": click.notice() });
    if let Err(error) = chat.post(&click.channel, Some(&click.message_ts), text).await {
        tracing::warn!(%error, "a decision could not be noted in its Slack thread");
    }
}

async fn decide(app: &Services, click: Click) -> Result<()> {
    let Click { action, target, user_name, user_id, .. } = click;
    let filled = |text: &str| Some(text.to_owned()).filter(|text| !text.is_empty());
    let decision = Decision {
        approver_name: filled(&user_name),
        approver_id: filled(&user_id),
        approver_source: Some(SOURCE.into()),
        ..Decision::default()
    };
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

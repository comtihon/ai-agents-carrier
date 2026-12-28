//! The two WebSockets a machine opens: one for control, and one per agent
//! process that carrier asked for.
//!
//! acp-web-proxy takes HTTP 401 and 403 for "revoked" and stops for good;
//! after anything else it tries again. So only a wrong credential is refused
//! with one of these, never a failure of carrier's own.

use std::sync::Arc;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::Request;
use axum::RequestExt;
use carrier_agents::acp::transport::MAX_MESSAGE_BYTES;
use carrier_agents::acp::{BoxSocket, Frame};
use carrier_agents::runners::{AuthenticatedRunner, RunnerSockets};
use carrier_core::Error;
use futures::{SinkExt, StreamExt};

use super::{authorization, open, AgentApi};
use crate::app::Services;
use crate::http::{Admitted, ApiError, Param, Proof, Routes};

pub fn routes(api: &Arc<AgentApi>) -> Routes {
    Routes::default()
        .open_socket("/acp/runners/connect", open(api, control))
        .open_socket("/acp/runners/connect/connections/{connection_id}", open(api, data))
}

/// `socket` as the hub reads it. It ends without a [`Frame::Close`] when the
/// network fails.
fn frames(socket: WebSocket) -> BoxSocket {
    let frames = socket
        .take_while(|message| std::future::ready(message.is_ok()))
        .filter_map(|message| std::future::ready(message.ok().and_then(received)))
        .sink_map_err(|error| Error::Unavailable(format!("runner socket: {error}")))
        .with(|frame| std::future::ready(Ok::<_, Error>(sent(frame))));
    Box::new(frames)
}

fn received(message: Message) -> Option<Frame> {
    match message {
        Message::Text(text) => Some(Frame::Text(text.as_str().to_owned())),
        Message::Binary(bytes) => String::from_utf8(bytes.to_vec()).ok().map(Frame::Text),
        Message::Ping(_) | Message::Pong(_) => Some(Frame::Ping),
        Message::Close(frame) => Some(match frame {
            Some(frame) => Frame::Close { code: frame.code, reason: frame.reason.as_str().to_owned() },
            None => Frame::Close { code: 1005, reason: String::new() },
        }),
    }
}

fn sent(frame: Frame) -> Message {
    match frame {
        Frame::Text(text) => Message::Text(text.into()),
        Frame::Ping => Message::Ping(Vec::new().into()),
        Frame::Close { code, reason } => Message::Close(Some(CloseFrame { code, reason: reason.into() })),
    }
}

struct Accepted {
    sockets: RunnerSockets,
    runner: AuthenticatedRunner,
    upgrade: WebSocketUpgrade,
}

/// Check the credential, then what else an upgrade needs.
async fn accept(api: &AgentApi, mut request: Request) -> Result<Accepted, ApiError> {
    let revoked = || ApiError::from(Error::Forbidden("Invalid runner credential".into()));
    let runners = api.runners().map_err(|_| revoked())?;
    let (parts, body) = std::mem::take(&mut request).into_parts();
    let runner = runners.sockets.authenticate(authorization(&parts)).await.map_err(|error| match error {
        Error::Unauthorized(_) => revoked(),
        other => {
            tracing::error!(error = %other, "a runner could not be authenticated");
            Error::Unavailable("Runner credentials cannot be checked right now, try again".into()).into()
        }
    })?;
    let mut request = Request::from_parts(parts, body);
    let upgrade = request.extract_parts::<WebSocketUpgrade>().await;
    let upgrade = upgrade.map_err(|refusal| ApiError::status(refusal.status(), refusal.body_text()))?;
    let upgrade = upgrade.max_message_size(MAX_MESSAGE_BYTES).max_frame_size(MAX_MESSAGE_BYTES);
    Ok(Accepted { sockets: runners.sockets.clone(), runner, upgrade })
}

async fn control(_: Arc<Services>, api: Arc<AgentApi>, request: Request) -> Result<Admitted, ApiError> {
    let Accepted { sockets, runner, upgrade } = accept(&api, request).await?;
    let proof = Proof::of(&runner);
    let serve = move |socket| async move { sockets.serve_control(&runner, frames(socket)).await };
    Ok(proof.admit(upgrade.on_upgrade(serve)))
}

async fn data(_: Arc<Services>, api: Arc<AgentApi>, mut request: Request) -> Result<Admitted, ApiError> {
    let Param(id) = request.extract_parts::<Param<String>>().await?;
    let Accepted { sockets, runner, upgrade } = accept(&api, request).await?;
    let proof = Proof::of(&runner);
    let serve = move |socket| async move { sockets.serve_data(&runner, &id, frames(socket)).await };
    Ok(proof.admit(upgrade.on_upgrade(serve)))
}

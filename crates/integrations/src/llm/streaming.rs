//! What the three wire formats share when the answer is streamed.
//!
//! A format puts its events together into the answer it would have given in
//! one piece, which is then read by the same code as that.

use std::collections::VecDeque;

use carrier_core::ports::{ChatEvent, ChatResponse, ChatStream};
use carrier_core::{Error, Result, Value};
use futures::stream::{self, BoxStream};
use futures::StreamExt;
use reqwest::Response;

use super::transport::Call;
use crate::shared::sse::EventStream;

/// Largest answer, protocol included.
const MAX_ANSWER: usize = 32 << 20;

/// Puts the events of one answer together.
pub(super) trait Assemble: Send + 'static {
    /// Add an event; the text it adds to the answer.
    fn take(&mut self, event: Value) -> String;
    /// Nothing that matters follows.
    fn ended(&self) -> bool;
    /// The model has finished, so the connection may close.
    fn whole(&self) -> bool;
    /// The answer as if it had not been streamed.
    fn finish(self) -> Value;
}

type Read = fn(&Call, &Value) -> Result<ChatResponse>;

struct Reading<A> {
    call: Call,
    bytes: BoxStream<'static, reqwest::Result<Vec<u8>>>,
    /// `false`: a gateway ignored that streaming was asked for.
    streamed: bool,
    events: EventStream,
    waiting: VecDeque<String>,
    body: Vec<u8>,
    size: usize,
    pieces: A,
    read: Read,
}

/// What comes next.
enum Rest<A> {
    Reading(Box<Reading<A>>),
    Answer(ChatResponse),
    Nothing,
}

type Step<A> = Option<(ChatEvent, Rest<A>)>;

/// `response` as the events callers see. Dropping it closes the connection,
/// which makes the provider stop.
pub(super) fn answer<A: Assemble>(call: Call, response: Response, pieces: A, read: Read) -> ChatStream {
    let kind = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default();
    let streamed = !kind.starts_with("application/json");
    let reading = Reading {
        call,
        bytes: response.bytes_stream().map(|chunk| chunk.map(Vec::from)).boxed(),
        streamed,
        events: EventStream::default(),
        waiting: VecDeque::new(),
        body: Vec::new(),
        size: 0,
        pieces,
        read,
    };
    let step = |rest: Rest<A>| async move {
        match rest {
            Rest::Reading(reading) => reading.next().await,
            Rest::Answer(answer) => Ok(Some((ChatEvent::Done(answer), Rest::Nothing))),
            Rest::Nothing => Ok(None),
        }
    };
    stream::try_unfold(Rest::Reading(Box::new(reading)), step).boxed()
}

impl<A: Assemble> Reading<A> {
    async fn next(mut self: Box<Self>) -> Result<Step<A>> {
        loop {
            while let Some(data) = self.waiting.pop_front() {
                if data.trim() == "[DONE]" {
                    return self.done();
                }
                // What is not JSON is not for us.
                let event: Value = serde_json::from_str(&data).unwrap_or_default();
                if !event["error"].is_null() {
                    return Err(self.call.broken(&event["error"]));
                }
                let text = self.pieces.take(event);
                if !text.is_empty() {
                    return Ok(Some((ChatEvent::Text(text), Rest::Reading(self))));
                }
                if self.pieces.ended() {
                    return self.done();
                }
            }
            let chunk = match self.bytes.next().await {
                None => return self.done(),
                Some(Ok(chunk)) => chunk,
                // Some servers hang up instead of ending the answer properly.
                Some(Err(_)) if self.streamed && self.pieces.whole() => return self.done(),
                Some(Err(error)) => {
                    let why = if error.is_timeout() { "it fell silent" } else { "the connection was lost" };
                    return Err(self.call.error(Error::Unavailable, &format!("the answer broke off: {why}")));
                }
            };
            self.size += chunk.len();
            if self.size > MAX_ANSWER {
                let why = format!("the answer is larger than {} MiB", MAX_ANSWER >> 20);
                return Err(self.call.error(Error::Upstream, &why));
            }
            if self.streamed {
                self.waiting.extend(self.events.feed(&chunk));
            } else {
                self.body.extend_from_slice(&chunk);
            }
        }
    }

    fn done(self) -> Result<Step<A>> {
        if !self.streamed {
            let answer = serde_json::from_slice(&self.body).unwrap_or_default();
            let answer = (self.read)(&self.call, &answer)?;
            let text = answer.message.content.clone();
            return Ok(Some(match text.is_empty() {
                true => (ChatEvent::Done(answer), Rest::Nothing),
                false => (ChatEvent::Text(text), Rest::Answer(answer)),
            }));
        }
        let answer = if self.pieces.whole() {
            self.pieces.finish()
        } else {
            let why = "the answer broke off: the connection was closed before its end";
            return Err(self.call.error(Error::Unavailable, why));
        };
        Ok(Some((ChatEvent::Done((self.read)(&self.call, &answer)?), Rest::Nothing)))
    }
}

//! Sockets that carry text frames, whoever opened them.

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::Error;
use futures::{Sink, SinkExt, Stream, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderMap, HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::WebSocketStream;

/// Largest message of the proxy protocol.
pub const MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;

pub const CONNECTION_ID_HEADER: &str = "acp-connection-id";
pub const LAST_SEQ_HEADER: &str = "acp-last-seq";

/// One WebSocket message as far as the protocol cares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Text(String),
    /// Sent: a ping. Received: a ping or a pong, that is a sign of life.
    Ping,
    /// The last frame in either direction.
    Close {
        code: u16,
        reason: String,
    },
}

/// An open WebSocket. The server adapts the sockets it accepts to this; ending
/// without a [`Frame::Close`] means the network failed.
pub trait FrameSocket: Stream<Item = Frame> + Sink<Frame, Error = Error> + Send + Unpin {}
impl<T: Stream<Item = Frame> + Sink<Frame, Error = Error> + Send + Unpin> FrameSocket for T {}

pub type BoxSocket = Box<dyn FrameSocket>;

/// Take up an earlier logical connection after `last_seq` of its frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resumption {
    pub connection_id: String,
    pub last_seq: u64,
}

pub struct Opened {
    pub connection_id: Option<String>,
    pub socket: BoxSocket,
}

/// The machine came back without the connection: its proxy, and the agent with
/// it, was started anew. The text is for the agent that tries next, too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restart {
    /// False when the proxy may as well have given up the agent, because the
    /// machine was away for long.
    pub certain: bool,
    /// For whoever looks into it.
    pub detail: String,
}

impl fmt::Display for Restart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = if self.certain {
            "the runner restarted while the agent was working"
        } else {
            "the runner was away for long and probably restarted while the agent was working"
        };
        write!(
            f,
            "{what}; what the agent was doing is lost. A frequent cause is running out of memory, so do not repeat the \
             same heavy command: build or test less at once ({})",
            self.detail
        )
    }
}

/// Why no socket could be opened.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DialError {
    /// Trying again cannot help, either.
    #[error("{0}")]
    Restarted(Restart),
    /// Trying again cannot help.
    #[error("{0}")]
    Lost(String),
    #[error("{0}")]
    Retry(String),
}

/// Opens the sockets of one logical proxy connection.
#[async_trait]
pub trait Dial: Send + Sync {
    /// `None` starts a new connection.
    async fn dial(&self, resume: Option<&Resumption>) -> Result<Opened, DialError>;
}

/// Dials an acp-web-proxy that listens (in a pod).
pub struct WebSocketDial {
    url: String,
    token: String,
}

impl WebSocketDial {
    pub fn new(agent_url: &str, token: &str) -> Self {
        let base = agent_url.trim_end_matches('/');
        // `http` → `ws`, `https` → `wss`.
        let base = base.strip_prefix("http").map_or_else(|| base.to_owned(), |rest| format!("ws{rest}"));
        Self { url: format!("{base}/acp"), token: token.to_owned() }
    }

    fn headers(&self, resume: Option<&Resumption>) -> Option<HeaderMap> {
        let mut headers = HeaderMap::new();
        let mut bearer = HeaderValue::from_str(&format!("Bearer {}", self.token)).ok()?;
        bearer.set_sensitive(true);
        headers.insert("authorization", bearer);
        if let Some(resume) = resume {
            headers.insert(
                HeaderName::from_static(CONNECTION_ID_HEADER),
                HeaderValue::from_str(&resume.connection_id).ok()?,
            );
            headers.insert(HeaderName::from_static(LAST_SEQ_HEADER), HeaderValue::from(resume.last_seq));
        }
        Some(headers)
    }
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

#[async_trait]
impl Dial for WebSocketDial {
    async fn dial(&self, resume: Option<&Resumption>) -> Result<Opened, DialError> {
        let retry = |why: String| DialError::Retry(format!("could not connect to {}: {why}", self.url));
        let mut request = self.url.as_str().into_client_request().map_err(|e| retry(e.to_string()))?;
        let headers =
            self.headers(resume).ok_or_else(|| DialError::Lost("invalid proxy token or connection id".into()))?;
        request.headers_mut().extend(headers);
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES));
        let connecting = tokio_tungstenite::connect_async_with_config(request, Some(config), true);
        let connected =
            tokio::time::timeout(CONNECT_TIMEOUT, connecting).await.map_err(|_| retry("timed out".into()))?;
        let (socket, response) = connected.map_err(|error| match &error {
            WsError::Http(response) if matches!(response.status().as_u16(), 401 | 403 | 404) => {
                DialError::Lost(format!("proxy refused the connection (HTTP {})", response.status().as_u16()))
            }
            _ => retry(error.to_string()),
        })?;
        let id = response.headers().get(CONNECTION_ID_HEADER).and_then(|v| v.to_str().ok()).map(str::to_owned);
        Ok(Opened { connection_id: id, socket: frames(socket) })
    }
}

/// A WebSocket of this crate's library as a [`FrameSocket`].
pub(crate) fn frames<S: AsyncRead + AsyncWrite + Send + Unpin + 'static>(socket: WebSocketStream<S>) -> BoxSocket {
    let frames = socket
        .take_while(|m| futures::future::ready(m.is_ok()))
        .filter_map(|m| futures::future::ready(m.ok().and_then(from_message)))
        .sink_map_err(|e: WsError| Error::Unavailable(format!("agent socket: {e}")))
        .with(|frame| futures::future::ready(Ok::<_, Error>(to_message(frame))));
    Box::new(frames)
}

fn from_message(message: Message) -> Option<Frame> {
    match message {
        Message::Text(text) => Some(Frame::Text(text.as_str().to_owned())),
        Message::Binary(bytes) => String::from_utf8(bytes.to_vec()).ok().map(Frame::Text),
        Message::Ping(_) | Message::Pong(_) => Some(Frame::Ping),
        Message::Close(frame) => Some(match frame {
            Some(f) => Frame::Close { code: f.code.into(), reason: f.reason.as_str().to_owned() },
            None => Frame::Close { code: 1005, reason: String::new() },
        }),
        Message::Frame(_) => None,
    }
}

fn to_message(frame: Frame) -> Message {
    match frame {
        Frame::Text(text) => Message::text(text),
        Frame::Ping => Message::Ping(Vec::new().into()),
        Frame::Close { code, reason } => {
            Message::Close(Some(CloseFrame { code: CloseCode::from(code), reason: reason.into() }))
        }
    }
}

/// One end of [`pipe`].
struct PipeEnd {
    incoming: mpsc::UnboundedReceiver<Frame>,
    outgoing: Option<mpsc::UnboundedSender<Frame>>,
}

/// Two connected sockets in memory.
pub fn pipe() -> (BoxSocket, BoxSocket) {
    let (a, from_a) = mpsc::unbounded_channel();
    let (b, from_b) = mpsc::unbounded_channel();
    (
        Box::new(PipeEnd { incoming: from_b, outgoing: Some(a) }),
        Box::new(PipeEnd { incoming: from_a, outgoing: Some(b) }),
    )
}

impl Stream for PipeEnd {
    type Item = Frame;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Frame>> {
        self.incoming.poll_recv(cx)
    }
}

impl Sink<Frame> for PipeEnd {
    type Error = Error;
    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }
    fn start_send(mut self: Pin<&mut Self>, frame: Frame) -> Result<(), Error> {
        let ends = matches!(frame, Frame::Close { .. });
        let sent = self.outgoing.as_ref().is_some_and(|tx| tx.send(frame).is_ok());
        if ends {
            self.outgoing = None;
        }
        sent.then_some(()).ok_or_else(|| Error::Unavailable("socket closed".into()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        self.outgoing = None;
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_address() {
        for (agent, socket) in [
            ("http://a:8000", "ws://a:8000/acp"),
            ("https://a/", "wss://a/acp"),
            ("http://http.svc:1", "ws://http.svc:1/acp"),
        ] {
            assert_eq!(WebSocketDial::new(agent, "t").url, socket);
        }
    }

    #[test]
    fn resume_headers() {
        let dial = WebSocketDial::new("http://a", "tok");
        assert_eq!(dial.headers(None).unwrap()["authorization"], "Bearer tok");
        let headers = dial.headers(Some(&Resumption { connection_id: "c1".into(), last_seq: 7 })).unwrap();
        assert_eq!(
            (&headers["Acp-Connection-Id"], &headers["Acp-Last-Seq"]),
            (&HeaderValue::from_static("c1"), &HeaderValue::from_static("7"))
        );
    }
}

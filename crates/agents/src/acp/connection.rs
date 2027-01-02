//! One logical connection to an agent behind acp-web-proxy.
//!
//! It outlives its sockets: the proxy numbers the frames it sends, carrier
//! counts what it received, and a new socket resumes after the last one.
//! Requests in flight stay pending meanwhile; their answers are replayed.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use carrier_core::{json, Error, Object, Value};
use futures::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};

use super::transport::{BoxSocket, Dial, DialError, Frame, Restart, Resumption};

const CLOSE_REPLAY_GAP: u16 = 4409;
const CLOSE_CONNECTION_ENDED: u16 = 4001;
const MAX_RECONNECTS: u32 = 20;
/// Events that may wait to be read.
const MAX_EVENTS: usize = 256;
/// A socket that does not take one frame in this time is considered dead.
pub(crate) const SEND_TIMEOUT: Duration = Duration::from_secs(60);
const PING_EVERY: Duration = Duration::from_secs(20);
/// Without a frame for this long the socket is considered dead.
const SILENCE: Duration = Duration::from_secs(80);

const METHOD_NOT_FOUND: i64 = -32601;
const INTERNAL_ERROR: i64 = -32603;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AcpError {
    /// The connection cannot be resumed: agent gone, replay gap, out of tries.
    #[error("{0}")]
    Lost(String),
    /// It cannot be resumed because the machine restarted.
    #[error("{0}")]
    Restarted(Restart),
    /// The agent (or the proxy) answered with an error.
    #[error("{message}")]
    Method { message: String, code: Option<i64>, data: Value },
    #[error("the agent did not answer {method} within {seconds}s")]
    Timeout { method: String, seconds: u64 },
}

impl AcpError {
    /// The method is one carrier does not implement.
    pub fn unknown_method(method: &str) -> Self {
        Self::Method {
            message: format!("client does not handle {method}"),
            code: Some(METHOD_NOT_FOUND),
            data: Value::Null,
        }
    }
}

impl From<AcpError> for Error {
    fn from(error: AcpError) -> Self {
        match error {
            AcpError::Lost(_) | AcpError::Restarted(_) | AcpError::Timeout { .. } => {
                Self::Unavailable(error.to_string())
            }
            AcpError::Method { .. } => Self::Upstream(error.to_string()),
        }
    }
}

/// Something the agent sent on its own.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Notification {
        method: String,
        params: Value,
    },
    /// Answer with [`Connection::respond`].
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// The answer to a request made with [`Connection::follow`].
    Answer {
        id: i64,
        result: Result<Value, AcpError>,
    },
}

/// An event with the number of its frame. The frames of a connection are
/// counted from 1 across its resumptions, answers included.
#[derive(Debug, Clone, PartialEq)]
pub struct Arrived {
    pub frame: u64,
    pub event: Event,
}

/// In the order the agent sent them. Everything sent before the answer to a
/// request is here by the time that answer is. Bounded: an agent that says
/// more than is read is slowed down, so keep reading while waiting for it.
pub type Events = mpsc::Receiver<Arrived>;

/// The answer to a request.
pub type Reply = oneshot::Receiver<Result<Value, AcpError>>;

/// Who gets the answer to a request.
enum Waiter {
    Reply(oneshot::Sender<Result<Value, AcpError>>),
    /// The reader of the events, in its place among them.
    Events,
}

enum Command {
    Send(Value),
    Request(i64, Value, Waiter),
    /// Tell when nothing is left to be sent.
    Flush(oneshot::Sender<()>),
    Close,
}

#[derive(Default)]
struct Shared {
    connection_id: Mutex<Option<String>>,
    lost: Mutex<Option<AcpError>>,
    next_id: AtomicI64,
    received: AtomicU64,
}

impl Shared {
    fn get<T: Clone>(slot: &Mutex<Option<T>>) -> Option<T> {
        slot.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn set<T>(slot: &Mutex<Option<T>>, value: T) {
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(value);
    }
}

/// Dropping it leaves the agent running for a while; see [`Self::close`].
pub struct Connection {
    commands: mpsc::UnboundedSender<Command>,
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Connection {
    /// Open a connection, or resume `from`. `first_id`: ids continue across a
    /// resumption, or a new request would take the id of an old one.
    pub async fn open(
        dial: Arc<dyn Dial>,
        from: Option<Resumption>,
        first_id: i64,
    ) -> Result<(Self, Events), DialError> {
        Self::open_with(dial, from, first_id, HashMap::new()).await
    }

    /// Resume `from` with the request `id` of [`Self::follow`] on its way; the
    /// next one gets the id after it.
    pub async fn resume(dial: Arc<dyn Dial>, from: Resumption, id: i64) -> Result<(Self, Events), DialError> {
        Self::open_with(dial, Some(from), id + 1, HashMap::from([(id, Waiter::Events)])).await
    }

    async fn open_with(
        dial: Arc<dyn Dial>,
        from: Option<Resumption>,
        first_id: i64,
        pending: HashMap<i64, Waiter>,
    ) -> Result<(Self, Events), DialError> {
        let opened = dial.dial(from.as_ref()).await?;
        let shared = Arc::new(Shared { next_id: AtomicI64::new(first_id), ..Shared::default() });
        if let Some(id) = opened.connection_id.or_else(|| from.as_ref().map(|f| f.connection_id.clone())) {
            Shared::set(&shared.connection_id, id);
        }
        let seen = from.as_ref().map_or(0, |from| from.last_seq);
        shared.received.store(seen, Ordering::SeqCst);
        let (commands, inbox) = mpsc::unbounded_channel();
        let (events, received) = mpsc::channel(MAX_EVENTS);
        let worker = Worker {
            dial,
            shared: Arc::clone(&shared),
            inbox,
            events,
            pending,
            flushes: Vec::new(),
            unclaimed: HashMap::new(),
            replays_below: from.as_ref().map_or(0, |_| first_id),
            outbox: VecDeque::new(),
            received: seen,
        };
        let task = tokio::spawn(worker.run(opened.socket));
        Ok((Self { commands, shared, task }, received))
    }

    pub fn connection_id(&self) -> Option<String> {
        Shared::get(&self.shared.connection_id)
    }

    /// The proxy names the connection in its first answer when it did not in
    /// the handshake.
    pub fn name(&self, id: &str) {
        if self.connection_id().is_none() {
            Shared::set(&self.shared.connection_id, id.to_owned());
        }
    }

    /// How many frames arrived, over every socket.
    pub fn received(&self) -> u64 {
        self.shared.received.load(Ordering::SeqCst)
    }

    /// Why the connection is gone for good.
    pub fn lost(&self) -> Option<AcpError> {
        Shared::get(&self.shared.lost)
    }

    /// The id the next request gets; stored for a resumption.
    pub fn next_id(&self) -> i64 {
        self.shared.next_id.load(Ordering::SeqCst)
    }

    fn command(&self, command: Command) {
        // A closed channel drops the command, and with it the reply sender:
        // whoever waits is told.
        let _ = self.commands.send(command);
    }

    /// Send a request; its id and where the answer arrives.
    pub fn start(&self, method: &str, params: Value) -> (i64, Reply) {
        let id = self.shared.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.command(Command::Request(id, message, Waiter::Reply(tx)));
        (id, rx)
    }

    /// Send a request whose answer comes as an [`Event::Answer`]; its id.
    pub fn follow(&self, method: &str, params: Value) -> i64 {
        let id = self.shared.next_id.fetch_add(1, Ordering::SeqCst);
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.command(Command::Request(id, message, Waiter::Events));
        id
    }

    /// Wait until a socket took everything sent so far.
    pub async fn flushed(&self) -> Result<(), AcpError> {
        let (tx, rx) = oneshot::channel();
        self.command(Command::Flush(tx));
        rx.await.map_err(|_| self.lost().unwrap_or_else(|| AcpError::Lost("connection closed".into())))
    }

    /// The answer to a request an earlier connection object sent.
    pub fn expect(&self, id: i64) -> Reply {
        let (tx, rx) = oneshot::channel();
        self.command(Command::Request(id, Value::Null, Waiter::Reply(tx)));
        rx
    }

    /// The outcome behind `reply`.
    pub async fn wait(&self, reply: Reply) -> Result<Value, AcpError> {
        reply.await.unwrap_or_else(|_| Err(self.lost().unwrap_or_else(|| AcpError::Lost("connection closed".into()))))
    }

    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, AcpError> {
        let (_, reply) = self.start(method, params);
        tokio::time::timeout(timeout, self.wait(reply))
            .await
            .unwrap_or_else(|_| Err(AcpError::Timeout { method: method.to_owned(), seconds: timeout.as_secs() }))
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.command(Command::Send(json!({ "jsonrpc": "2.0", "method": method, "params": params })));
    }

    pub fn respond(&self, id: Value, result: Result<Value, AcpError>) {
        let message = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => {
                let code = match &error {
                    AcpError::Method { code: Some(code), .. } => *code,
                    _ => INTERNAL_ERROR,
                };
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": error.to_string() } })
            }
        };
        self.command(Command::Send(message));
    }

    /// End the agent process and the connection.
    pub async fn shut_down(self) {
        if self.lost().is_none() {
            let _ = self.request("_proxy/shutdown", json!({}), Duration::from_secs(15)).await;
        }
        self.close().await;
    }

    /// Close the socket. The proxy keeps the agent for its idle time.
    pub async fn close(mut self) {
        self.command(Command::Close);
        let _ = tokio::time::timeout(Duration::from_secs(5), &mut self.task).await;
    }
}

struct Worker {
    dial: Arc<dyn Dial>,
    shared: Arc<Shared>,
    inbox: mpsc::UnboundedReceiver<Command>,
    events: mpsc::Sender<Arrived>,
    pending: HashMap<i64, Waiter>,
    flushes: Vec<oneshot::Sender<()>>,
    /// Answers replayed before [`Connection::expect`] asked for them.
    unclaimed: HashMap<i64, Result<Value, AcpError>>,
    /// Ids below were given out by the connection object this one replaces.
    replays_below: i64,
    /// Not yet accepted by a socket.
    outbox: VecDeque<String>,
    received: u64,
}

enum SocketEnd {
    Closed,
    Broken,
    Lost(String),
}

/// The next frame, once there is room for the event it may be.
async fn next_frame(events: &mpsc::Sender<Arrived>, socket: &mut BoxSocket) -> Option<Frame> {
    // An error means that nobody reads events any more.
    drop(events.reserve().await);
    socket.next().await
}

impl Worker {
    async fn run(mut self, mut socket: BoxSocket) {
        let mut attempts = 0;
        loop {
            let before = self.received;
            match self.serve(&mut socket).await {
                SocketEnd::Closed => return,
                SocketEnd::Lost(why) => return self.lose(AcpError::Lost(why)),
                SocketEnd::Broken => {}
            }
            if self.received > before {
                attempts = 0;
            }
            socket = loop {
                attempts += 1;
                if attempts > MAX_RECONNECTS {
                    let why = format!("could not reconnect after {MAX_RECONNECTS} attempts");
                    return self.lose(AcpError::Lost(why));
                }
                tokio::time::sleep(Duration::from_secs(u64::from(attempts.min(15)))).await;
                let Some(connection_id) = Shared::get(&self.shared.connection_id) else {
                    let why = "the connection dropped before the proxy named it";
                    return self.lose(AcpError::Lost(why.into()));
                };
                let resume = Resumption { connection_id, last_seq: self.received };
                match self.dial.dial(Some(&resume)).await {
                    Ok(opened) => {
                        tracing::info!(
                            connection = resume.connection_id,
                            frame = self.received,
                            "ACP connection resumed"
                        );
                        break opened.socket;
                    }
                    Err(DialError::Lost(why)) => return self.lose(AcpError::Lost(why)),
                    Err(DialError::Restarted(restart)) => return self.lose(AcpError::Restarted(restart)),
                    Err(DialError::Retry(why)) => {
                        tracing::warn!(connection = resume.connection_id, why, "ACP reconnect failed")
                    }
                }
            };
        }
    }

    fn lose(&mut self, why: AcpError) {
        Shared::set(&self.shared.lost, why.clone());
        for (_, waiter) in self.pending.drain() {
            // The reader of the events sees them end.
            if let Waiter::Reply(reply) = waiter {
                let _ = reply.send(Err(why.clone()));
            }
        }
    }

    async fn serve(&mut self, socket: &mut BoxSocket) -> SocketEnd {
        let mut ping = tokio::time::interval_at(Instant::now() + PING_EVERY, PING_EVERY);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut heard = Instant::now();
        loop {
            while let Some(frame) = self.outbox.front() {
                match tokio::time::timeout(SEND_TIMEOUT, socket.send(Frame::Text(frame.clone()))).await {
                    Ok(Ok(())) => drop(self.outbox.pop_front()),
                    Ok(Err(_)) => return self.drain(socket).await,
                    Err(_) => return SocketEnd::Broken,
                }
            }
            for flushed in self.flushes.drain(..) {
                let _ = flushed.send(());
            }
            tokio::select! {
                frame = next_frame(&self.events, socket) => {
                    heard = Instant::now();
                    if let Some(end) = self.take(frame) {
                        return end;
                    }
                }
                command = self.inbox.recv() => match command {
                    Some(Command::Send(message)) => self.outbox.push_back(message.to_string()),
                    Some(Command::Flush(flushed)) => self.flushes.push(flushed),
                    Some(Command::Request(id, message, mut waiter)) => {
                        if let Waiter::Reply(reply) = waiter {
                            if let Some(answer) = self.unclaimed.remove(&id) {
                                let _ = reply.send(answer);
                                continue;
                            }
                            waiter = Waiter::Reply(reply);
                        }
                        self.pending.insert(id, waiter);
                        if !message.is_null() {
                            self.outbox.push_back(message.to_string());
                        }
                    }
                    Some(Command::Close) | None => {
                        let _ = socket.send(Frame::Close { code: 1000, reason: String::new() }).await;
                        let _ = socket.close().await;
                        return SocketEnd::Closed;
                    }
                },
                _ = ping.tick() => {
                    if self.events.capacity() == 0 && !self.events.is_closed() {
                        // Not the socket is silent: it is not being read.
                        heard = Instant::now();
                    }
                    let sent = tokio::time::timeout(SEND_TIMEOUT, socket.send(Frame::Ping)).await;
                    if heard.elapsed() > SILENCE || !matches!(sent, Ok(Ok(()))) {
                        return SocketEnd::Broken;
                    }
                }
            }
        }
    }

    /// A socket that takes no more frames may still have some, and the reason
    /// it was closed.
    async fn drain(&mut self, socket: &mut BoxSocket) -> SocketEnd {
        loop {
            let Ok(frame) = tokio::time::timeout(Duration::from_secs(1), next_frame(&self.events, socket)).await else {
                return SocketEnd::Broken;
            };
            if let Some(end) = self.take(frame) {
                return end;
            }
        }
    }

    fn take(&mut self, frame: Option<Frame>) -> Option<SocketEnd> {
        match frame {
            None => Some(SocketEnd::Broken),
            Some(Frame::Ping) => None,
            Some(Frame::Close { code: code @ (CLOSE_REPLAY_GAP | CLOSE_CONNECTION_ENDED), .. }) => {
                Some(SocketEnd::Lost(format!("proxy ended the connection (close code {code})")))
            }
            Some(Frame::Close { .. }) => Some(SocketEnd::Broken),
            Some(Frame::Text(text)) => {
                self.received += 1;
                self.shared.received.store(self.received, Ordering::SeqCst);
                self.dispatch(&text);
                None
            }
        }
    }

    fn dispatch(&mut self, text: &str) {
        let Ok(mut message) = serde_json::from_str::<Object>(text) else {
            tracing::warn!("ACP frame that is not a JSON object dropped");
            return;
        };
        let id = message.remove("id").filter(|id| !id.is_null());
        let Some(Value::String(method)) = message.remove("method") else {
            let Some(id) = id.and_then(|id| id.as_i64()) else { return };
            let result = match message.remove("error").filter(|e| !e.is_null()) {
                Some(mut error) => Err(AcpError::Method {
                    message: error["message"].as_str().unwrap_or("error").to_owned(),
                    code: error["code"].as_i64(),
                    data: error.get_mut("data").map(Value::take).unwrap_or_default(),
                }),
                None => Ok(message.remove("result").unwrap_or_default()),
            };
            match self.pending.remove(&id) {
                Some(Waiter::Reply(reply)) => drop(reply.send(result)),
                Some(Waiter::Events) => self.tell(Event::Answer { id, result }),
                None if id < self.replays_below => drop(self.unclaimed.insert(id, result)),
                None => {}
            }
            return;
        };
        let params = message.remove("params").unwrap_or_else(|| json!({}));
        self.tell(match id {
            Some(id) => Event::Request { id, method, params },
            None => Event::Notification { method, params },
        });
    }

    fn tell(&self, event: Event) {
        // There is room: a frame is only read when there is.
        let _ = self.events.try_send(Arrived { frame: self.received, event });
    }
}

#[cfg(test)]
#[path = "connection_tests.rs"]
mod tests;

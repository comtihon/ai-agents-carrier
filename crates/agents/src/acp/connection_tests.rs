use std::pin::Pin;
use std::task::{Context, Poll};

use super::super::transport::{pipe, Opened};
use super::*;
use async_trait::async_trait;

/// Hands out prepared sockets and notes how they were asked for.
struct Prepared {
    sockets: Mutex<VecDeque<Result<BoxSocket, DialError>>>,
    asked: Mutex<Vec<Option<Resumption>>>,
}

#[async_trait]
impl Dial for Prepared {
    async fn dial(&self, resume: Option<&Resumption>) -> Result<Opened, DialError> {
        self.asked.lock().unwrap().push(resume.cloned());
        let next = self.sockets.lock().unwrap().pop_front();
        next.unwrap_or_else(|| Err(DialError::Retry("no socket".into())))
            .map(|socket| Opened { connection_id: Some("c1".into()), socket })
    }
}

fn prepared(sockets: impl IntoIterator<Item = Result<BoxSocket, DialError>>) -> Arc<Prepared> {
    Arc::new(Prepared { sockets: Mutex::new(sockets.into_iter().collect()), asked: Mutex::default() })
}

async fn text(socket: &mut BoxSocket) -> Value {
    match socket.next().await {
        Some(Frame::Text(text)) => serde_json::from_str(&text).unwrap(),
        other => panic!("{other:?}"),
    }
}

async fn say(socket: &mut BoxSocket, message: Value) {
    socket.send(Frame::Text(message.to_string())).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn requests_answers_and_events_in_order() {
    let (ours, mut proxy) = pipe();
    let (connection, mut events) = Connection::open(prepared([Ok(ours)]), None, 1).await.unwrap();
    assert_eq!(connection.connection_id().as_deref(), Some("c1"));
    let (id, reply) = connection.start("session/new", json!({"cwd": "/w"}));
    assert_eq!(
        text(&mut proxy).await,
        json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {"cwd": "/w"}})
    );
    say(&mut proxy, json!({"method": "session/update", "params": {"a": 1}})).await;
    say(&mut proxy, json!({"id": 7, "method": "session/request_permission", "params": {}})).await;
    say(&mut proxy, json!({"id": id, "result": {"sessionId": "s"}})).await;
    assert_eq!(connection.wait(reply).await, Ok(json!({"sessionId": "s"})));
    assert_eq!(
        events.try_recv().unwrap(),
        Arrived { frame: 1, event: Event::Notification { method: "session/update".into(), params: json!({"a": 1}) } }
    );
    let Event::Request { id, method, .. } = events.try_recv().unwrap().event else { panic!() };
    connection.respond(id.clone(), Err(AcpError::unknown_method(&method)));
    assert_eq!(
        text(&mut proxy).await,
        json!({"jsonrpc": "2.0", "id": 7, "error": {"code": -32601, "message": "client does not handle session/request_permission"}})
    );
    let (_, reply) = connection.start("x", json!({}));
    text(&mut proxy).await;
    say(&mut proxy, json!({"id": 2, "error": {"code": 5, "message": "no", "data": {"k": 1}}})).await;
    assert_eq!(
        connection.wait(reply).await,
        Err(AcpError::Method { message: "no".into(), code: Some(5), data: json!({"k": 1}) })
    );
}

#[tokio::test(start_paused = true)]
async fn a_dropped_socket_is_resumed_and_the_answer_still_arrives() {
    let ((first, mut proxy1), (second, mut proxy2)) = (pipe(), pipe());
    let dial = prepared([Ok(first), Err(DialError::Retry("down".into())), Ok(second)]);
    let (connection, _events) = Connection::open(dial.clone(), None, 1).await.unwrap();
    let (_, reply) = connection.start("session/prompt", json!({}));
    text(&mut proxy1).await;
    say(&mut proxy1, json!({"method": "session/update"})).await;
    drop(proxy1);
    say(&mut proxy2, json!({"id": 1, "result": "done"})).await;
    assert_eq!(connection.wait(reply).await, Ok(json!("done")));
    let resume = Some(Resumption { connection_id: "c1".into(), last_seq: 1 });
    assert_eq!(*dial.asked.lock().unwrap(), [None, resume.clone(), resume]);
}

#[tokio::test(start_paused = true)]
async fn what_was_not_sent_goes_out_on_the_next_socket() {
    let ((first, proxy1), (second, mut proxy2)) = (pipe(), pipe());
    let (connection, _events) = Connection::open(prepared([Ok(first), Ok(second)]), None, 1).await.unwrap();
    drop(proxy1);
    connection.notify("session/cancel", json!({}));
    assert_eq!(text(&mut proxy2).await["method"], "session/cancel");
}

#[tokio::test(start_paused = true)]
async fn a_connection_that_cannot_be_resumed_fails_what_waits() {
    for (code, refusal, says) in [
        (Some(4409), None, "proxy ended the connection (close code 4409)"),
        (Some(4001), None, "proxy ended the connection (close code 4001)"),
        (Some(1006), Some("proxy refused the connection (HTTP 404)"), "proxy refused the connection (HTTP 404)"),
        (None, None, "could not reconnect after 20 attempts"),
    ] {
        let (ours, mut proxy) = pipe();
        let refused = refusal.map(|why| Err(DialError::Lost(why.into())));
        let (connection, _events) =
            Connection::open(prepared([Ok(ours)].into_iter().chain(refused)), None, 1).await.unwrap();
        let (_, reply) = connection.start("session/prompt", json!({}));
        text(&mut proxy).await;
        if let Some(code) = code {
            proxy.send(Frame::Close { code, reason: String::new() }).await.unwrap();
        }
        drop(proxy);
        assert_eq!(connection.wait(reply).await, Err(AcpError::Lost(says.into())));
        assert_eq!(connection.lost(), Some(AcpError::Lost(says.into())));
        let late = connection.request("x", json!({}), Duration::from_secs(1)).await;
        assert_eq!(late, Err(AcpError::Lost(says.into())));
    }
}

#[tokio::test(start_paused = true)]
async fn resuming_from_storage_expects_the_old_answer() {
    let (ours, mut proxy) = pipe();
    let from = Resumption { connection_id: "c1".into(), last_seq: 0 };
    let (connection, _events) = Connection::open(prepared([Ok(ours)]), Some(from), 9).await.unwrap();
    for (id, early) in [(4, true), (5, false)] {
        let answer = json!({"id": id, "result": id});
        if early {
            say(&mut proxy, answer.clone()).await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let reply = connection.expect(id);
        tokio::time::sleep(Duration::from_millis(1)).await;
        if !early {
            say(&mut proxy, answer).await;
        }
        assert_eq!(connection.wait(reply).await, Ok(json!(id)));
    }
    assert_eq!(connection.next_id(), 9);
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_never_comes_times_out() {
    let (ours, _proxy) = pipe();
    let (connection, _events) = Connection::open(prepared([Ok(ours)]), None, 1).await.unwrap();
    let error = connection.request("initialize", json!({}), Duration::from_secs(5)).await.unwrap_err();
    assert_eq!(error.to_string(), "the agent did not answer initialize within 5s");
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_says_more_than_is_read_is_slowed_down() {
    let (ours, mut proxy) = pipe();
    let dial = prepared([Ok(ours)]);
    let (connection, mut events) = Connection::open(dial.clone(), None, 1).await.unwrap();
    let (id, reply) = connection.start("session/prompt", json!({}));
    for n in 0..1000 {
        say(&mut proxy, json!({"method": "session/update", "params": n})).await;
    }
    say(&mut proxy, json!({"id": id, "result": "done"})).await;
    // Longer than a silent socket is kept.
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert_eq!(events.len(), MAX_EVENTS);
    connection.notify("session/cancel", json!({}));
    for n in 0..1000 {
        let Some(Arrived { event: Event::Notification { params, .. }, .. }) = events.recv().await else { panic!() };
        assert_eq!(params, json!(n));
    }
    assert_eq!(connection.wait(reply).await, Ok(json!("done")));
    assert_eq!(dial.asked.lock().unwrap().len(), 1);
}

/// Gives nothing and takes nothing.
struct Stuck;

impl futures::Stream for Stuck {
    type Item = Frame;
    fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Frame>> {
        Poll::Pending
    }
}

impl futures::Sink<Frame> for Stuck {
    type Error = Error;
    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Pending
    }
    fn start_send(self: Pin<&mut Self>, _: Frame) -> Result<(), Error> {
        Ok(())
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Pending
    }
    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Pending
    }
}

#[tokio::test(start_paused = true)]
async fn a_socket_that_takes_nothing_is_replaced() {
    let (second, mut proxy) = pipe();
    let (connection, _events) =
        Connection::open(prepared([Ok(Box::new(Stuck) as BoxSocket), Ok(second)]), None, 1).await.unwrap();
    connection.notify("session/cancel", json!({}));
    let sent = tokio::time::timeout(Duration::from_secs(120), text(&mut proxy)).await.unwrap();
    assert_eq!(sent["method"], "session/cancel");
}

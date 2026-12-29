use std::pin::Pin;
use std::task::{Context, Poll as Step};
use std::time::Duration;

use carrier_core::model::Caller;
use carrier_core::{json, Error};
use futures::{Sink, Stream, StreamExt};

use super::*;
use crate::acp::{pipe, Dial, DialError, Frame, Resumption};
use crate::runners::hub::{told_to_close, Session};

#[tokio::test(start_paused = true)]
async fn a_step_gets_the_data_socket_the_machine_opens() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    let mut machine =
        connect(&world, &runner, json!({"agents": ["claude"], "workspace": "/w", "commit": "x", "tz": "UTC"})).await;
    let stored = world.hub.runners.get("r").await.unwrap().unwrap();
    assert_eq!(
        (stored.default_agent.as_deref(), &stored.labels["workspace"], stored.commit.as_str()),
        (Some("claude"), &"/w".to_owned(), "")
    );
    assert!(world.hub.is_online("r").await.unwrap());

    let dial = world.hub.dial("r", Duration::from_secs(5));
    let opening = tokio::spawn(async move { dial.dial(None).await.map(|o| (o.connection_id, o.socket)) });
    let ask = next(&mut machine).await;
    assert_eq!(
        (&ask["method"], &ask["params"]["resume"], &ask["params"]["last_seq"]),
        (&json!("_proxy/open"), &json!(false), &json!(0))
    );
    let connection = ask["params"]["connection_id"].as_str().unwrap().to_owned();
    say(&mut machine, json!({"jsonrpc": "2.0", "id": ask["id"], "result": {"connection_id": connection}})).await;
    let (server, mut agent) = pipe();
    world.sockets.serve_data(&shown(&runner), &connection, server).await;
    let (id, mut socket) = opening.await.unwrap().ok().unwrap();
    assert_eq!(id.as_deref(), Some(connection.as_str()));
    say(&mut agent, json!({"hello": 1})).await;
    assert_eq!(next(&mut socket).await, json!({"hello": 1}));

    let (server, mut stranger) = pipe();
    world.sockets.serve_data(&shown(&runner), "nobody-asked", server).await;
    assert_eq!(stranger.next().await, Some(Frame::Close { code: 4404, reason: "unknown connection".into() }));

    // A connection the machine no longer has is lost for good.
    let dial = world.hub.dial("r", Duration::from_secs(5));
    let from = Resumption { connection_id: connection, last_seq: 3 };
    let opening = tokio::spawn(async move { dial.dial(Some(&from)).await.err() });
    let ask = next(&mut machine).await;
    assert_eq!((&ask["params"]["resume"], &ask["params"]["last_seq"]), (&json!(true), &json!(3)));
    say(&mut machine, json!({"id": ask["id"], "error": {"code": 1, "message": "unknown connection c"}})).await;
    assert!(matches!(opening.await.unwrap(), Some(DialError::Lost(_))));
}

#[tokio::test(start_paused = true)]
async fn an_offline_machine_is_waited_for_only_so_long() {
    let world = world();
    add(&world, json!({"id": "r"})).await;
    let refused = world.hub.dial("r", Duration::from_secs(5)).dial(None).await.err();
    assert_eq!(refused, Some(DialError::Retry("runner r did not come online within 5s".into())));
}

#[tokio::test(start_paused = true)]
async fn control_sockets_are_replaced_revoked_and_handed_over() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    let mut first = connect(&world, &runner, json!({})).await;
    let mut second = connect(&world, &runner, json!({})).await;
    assert!(next(&mut first).await["closed"].as_str().unwrap().contains("code: 4000"));
    assert!(world.hub.is_here("r"));
    say(&mut second, json!({"id": 5, "method": "_proxy/what"})).await;
    assert_eq!(next(&mut second).await["error"]["code"], -32601);

    world.machines.revoke(&Caller::System, "r").await.unwrap();
    assert!(next(&mut second).await["closed"].as_str().unwrap().contains("code: 4403"));
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(!world.hub.is_online("r").await.unwrap());

    let runner = add(&world, json!({"id": "s"})).await;
    let mut third = connect(&world, &runner, json!({})).await;
    let hub = world.hub.clone();
    let waiting = tokio::spawn(async move { hub.wait_here("s2", Duration::from_secs(1)).await });
    tokio::task::yield_now().await;
    world.hub.retire();
    assert!(next(&mut third).await["closed"].as_str().unwrap().contains("code: 4000"));
    let (server, mut late) = pipe();
    world.sockets.serve_control(&shown(&runner), server).await;
    assert!(next(&mut late).await["closed"].as_str().unwrap().contains("code: 4000"));
    // The step's own deadline still holds, but nothing new is started.
    assert!(!waiting.await.unwrap());
    assert!(tokio::time::timeout(Duration::from_secs(60), world.hub.wait_here("s", Duration::from_secs(1)))
        .await
        .is_err());
}

/// A socket whose other end takes nothing.
struct Stuck;

impl Stream for Stuck {
    type Item = Frame;
    fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Step<Option<Frame>> {
        Step::Pending
    }
}

impl Sink<Frame> for Stuck {
    type Error = Error;
    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Step<Result<(), Error>> {
        Step::Pending
    }
    fn start_send(self: Pin<&mut Self>, _: Frame) -> Result<(), Error> {
        Ok(())
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Step<Result<(), Error>> {
        Step::Pending
    }
    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Step<Result<(), Error>> {
        Step::Pending
    }
}

#[tokio::test(start_paused = true)]
async fn a_machine_that_takes_nothing_is_dropped() {
    let world = world();
    let runner = shown(&add(&world, json!({"id": "r"})).await);
    let served = world.sockets.serve_control(&runner, Box::new(Stuck));
    tokio::time::timeout(Duration::from_secs(120), served).await.expect("the socket is given up");
    assert!(!world.hub.is_here("r"));
    let data = world.sockets.serve_data(&runner, "nobody-asked", Box::new(Stuck));
    tokio::time::timeout(Duration::from_secs(120), data).await.expect("the socket is given up");
}

#[tokio::test]
async fn messages_for_a_machine_do_not_pile_up() {
    let (session, mut orders) = Session::new("r");
    let sent = (0..10_000).take_while(|n| session.send(json!(n)).is_ok()).count();
    assert!(sent < 1000, "{sent}");
    assert_eq!(told_to_close(&mut orders.closing).await, 4000);
}

/// The next request for a data socket.
async fn asked(machine: &mut BoxSocket) -> Value {
    let ask = next(machine).await;
    assert_eq!(ask["method"], "_proxy/open", "{ask}");
    ask
}

#[tokio::test(start_paused = true)]
async fn a_step_that_stops_waiting_leaves_nothing() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    let mut machine = connect(&world, &runner, json!({})).await;
    let dial = world.hub.dial("r", Duration::from_secs(5));
    tokio::select! {
        _ = dial.dial(None) => panic!("nobody answered"),
        _ = asked(&mut machine) => {}
    }
    assert_eq!((world.hub.awaited(), world.hub.session("r").unwrap().waiting()), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn a_connection_asked_for_anew_is_not_forgotten_with_the_first_request() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    let mut machine = connect(&world, &runner, json!({})).await;
    let from = Resumption { connection_id: "c".into(), last_seq: 0 };
    let dial = world.hub.dial("r", Duration::from_secs(5));
    let (first, second) = (dial.dial(Some(&from)), dial.dial(Some(&from)));
    let answers = async {
        for _ in 0..2 {
            let ask = asked(&mut machine).await;
            say(&mut machine, json!({"id": ask["id"], "result": {}})).await;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        let (server, agent) = pipe();
        world.sockets.serve_data(&shown(&runner), "c", server).await;
        agent
    };
    let (first, second, _agent) = tokio::join!(first, second, answers);
    assert!(matches!(first.err(), Some(DialError::Retry(_))));
    assert!(second.is_ok());
}

#[tokio::test(start_paused = true)]
async fn revoking_a_machine_ends_its_agents_connections() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    let mut machine = connect(&world, &runner, json!({})).await;
    let from = Resumption { connection_id: "c".into(), last_seq: 0 };
    let dial = world.hub.dial("r", Duration::from_secs(600));
    let answers = async {
        let ask = asked(&mut machine).await;
        say(&mut machine, json!({"id": ask["id"], "result": {}})).await;
        let (server, agent) = pipe();
        world.sockets.serve_data(&shown(&runner), "c", server).await;
        agent
    };
    let (opened, mut agent) = tokio::join!(dial.dial(Some(&from)), answers);
    let mut socket = opened.ok().unwrap().socket;
    say(&mut agent, json!({"n": 1})).await;
    assert_eq!(next(&mut socket).await, json!({"n": 1}));

    world.machines.revoke(&Caller::System, "r").await.unwrap();
    assert_eq!(socket.next().await, None);
    // Nobody waits ten minutes for a machine that will not come back.
    let again = tokio::time::timeout(Duration::from_secs(30), dial.dial(Some(&from))).await.unwrap();
    assert_eq!(again.err(), Some(DialError::Lost("runner r was disconnected in carrier".into())));
}

#[tokio::test(start_paused = true)]
async fn a_machine_revoked_by_another_replica_is_let_go() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    let mut machine = connect(&world, &runner, json!({})).await;
    world.hub.runners.delete("r").await.unwrap();
    let told = tokio::time::timeout(Duration::from_secs(90), next(&mut machine)).await.unwrap();
    assert!(told["closed"].as_str().unwrap().contains("code: 4403"), "{told}");

    // Revoked between its request and the upgrade.
    let mut late = {
        let (server, machine) = pipe();
        let (sockets, runner) = (world.sockets.clone(), shown(&runner));
        tokio::spawn(async move { sockets.serve_control(&runner, server).await });
        machine
    };
    assert!(next(&mut late).await["closed"].as_str().unwrap().contains("code: 4403"));
    assert!(!world.hub.is_here("r"));
}

#[tokio::test(start_paused = true)]
async fn a_replaced_socket_does_not_speak_for_its_machine() {
    // Which of its events a socket sees first is up to chance.
    for _ in 0..20 {
        let world = world();
        let runner = add(&world, json!({"id": "r"})).await;
        let mut first = connect(&world, &runner, json!({"agents": ["old"]})).await;
        let (session, _orders) = Session::new("r");
        say(&mut first, json!({"id": 1, "method": "_proxy/register", "params": {"agents": ["old"]}})).await;
        assert!(world.hub.attach(&session));
        let register = |runner: &mut Runner| {
            runner.agents = vec!["new".into()];
            true
        };
        crate::model::edit(&*world.hub.runners, "r", register).await.unwrap();
        while first.next().await.is_some_and(|frame| !matches!(frame, Frame::Close { .. })) {}
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(world.hub.runners.get("r").await.unwrap().unwrap().agents, ["new"]);
    }
}

#[tokio::test]
async fn a_process_that_leaves_takes_no_machine() {
    let world = world();
    world.hub.retire();
    assert!(!world.hub.attach(&Session::new("r").0));
    assert!(!world.hub.is_here("r"));
}

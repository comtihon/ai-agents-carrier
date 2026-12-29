//! What a step and the machine's owner learn when a connection is lost.

use carrier_core::model::Caller;
use carrier_core::ports::{AgentRuntime, AgentTask, Launched};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::acp::{Dial, DialError, Restart, Resumption};
use crate::runners::hub::Session;
use crate::runtimes::RunnerRuntime;
use crate::testing::{agent_with, Bench};

const UNKNOWN: &str = "unknown connection c";

/// A connection to the machine `r` that was open on its first control socket.
async fn opened(world: &World) -> (Runner, BoxSocket, RunnerDial) {
    let runner = add(world, json!({"id": "r", "name": "box"})).await;
    let mut machine = connect(world, &runner, json!({})).await;
    let dial = world.hub.dial("r", Duration::from_secs(600));
    resumed(world, &runner, &mut machine, &dial).await;
    (runner, machine, dial)
}

fn from() -> Resumption {
    Resumption { connection_id: "c".into(), last_seq: 0 }
}

/// The machine still has the connection.
async fn resumed(world: &World, runner: &Runner, machine: &mut BoxSocket, dial: &RunnerDial) {
    let from = from();
    let answers = async {
        let ask = next(machine).await;
        say(machine, json!({"id": ask["id"], "result": {}})).await;
        world.sockets.serve_data(&shown(runner), "c", pipe().0).await;
    };
    assert!(tokio::join!(dial.dial(Some(&from)), answers).0.is_ok());
}

/// The machine refuses to resume.
async fn refused(machine: &mut BoxSocket, dial: &RunnerDial, why: &str) -> DialError {
    let from = from();
    let answers = async {
        let ask = next(machine).await;
        say(machine, json!({"id": ask["id"], "error": {"code": -32602, "message": why}})).await;
    };
    tokio::join!(dial.dial(Some(&from)), answers).0.err().unwrap()
}

fn restarted(certain: bool) -> DialError {
    DialError::Restarted(Restart { certain, detail: format!("runner r: {UNKNOWN}") })
}

fn lost(why: &str) -> DialError {
    DialError::Lost(format!("runner r: {why}"))
}

#[tokio::test(start_paused = true)]
async fn a_machine_that_came_back_without_the_connection_has_restarted() {
    let world = world();
    let (runner, _old, dial) = opened(&world).await;
    let mut machine = connect(&world, &runner, json!({})).await;
    assert_eq!(refused(&mut machine, &dial, UNKNOWN).await, restarted(true));
}

#[tokio::test(start_paused = true)]
async fn after_a_long_absence_a_restart_is_only_probable() {
    let world = world();
    let (runner, old, dial) = opened(&world).await;
    drop(old);
    let comes_back = async {
        tokio::time::sleep(Duration::from_secs(9 * 60)).await;
        let mut machine = connect(&world, &runner, json!({})).await;
        let ask = next(&mut machine).await;
        say(&mut machine, json!({"id": ask["id"], "error": {"code": -32602, "message": UNKNOWN}})).await;
    };
    // The step notices at once that the machine is gone.
    while world.hub.is_here("r") {
        tokio::task::yield_now().await;
    }
    let from = from();
    assert_eq!(tokio::join!(dial.dial(Some(&from)), comes_back).0.err(), Some(restarted(false)));
}

#[tokio::test(start_paused = true)]
async fn an_ended_connection_is_no_restart() {
    let world = world();
    // The machine never went away.
    let (runner, mut machine, dial) = opened(&world).await;
    assert_eq!(refused(&mut machine, &dial, UNKNOWN).await, lost(UNKNOWN));
    // It did, and still knew the connection: the same proxy.
    let mut machine = connect(&world, &runner, json!({})).await;
    assert_eq!(refused(&mut machine, &dial, "connection c has ended").await, lost("connection c has ended"));
    // After it was resumed there, the new control socket is the known one.
    resumed(&world, &runner, &mut machine, &dial).await;
    assert_eq!(refused(&mut machine, &dial, UNKNOWN).await, lost(UNKNOWN));
}

#[tokio::test(start_paused = true)]
async fn a_new_carrier_does_not_guess() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    let mut machine = connect(&world, &runner, json!({})).await;
    let dial = world.hub.dial("r", Duration::from_secs(5));
    assert_eq!(refused(&mut machine, &dial, UNKNOWN).await, lost(UNKNOWN));
}

/// The count and the time as the API shows them.
async fn restarts(world: &World) -> (Option<Value>, bool) {
    let runner = world.hub.runners.get("r").await.unwrap().unwrap();
    let shown = world.machines.present(&Caller::System, &runner).await.unwrap();
    let at = shown.get("last_restart_while_working");
    (shown.get("restarts_while_working").cloned(), at.is_some_and(Value::is_string))
}

#[tokio::test]
async fn a_restart_is_counted_once_and_shown() {
    let world = world();
    add(&world, json!({"id": "r", "name": "box"})).await;
    assert_eq!(restarts(&world).await, (None, false));
    for count in 1..=2 {
        assert!(world.hub.attach(&Session::new("r").0));
        // Two agents worked there.
        world.hub.count_restart("r").await;
        world.hub.count_restart("r").await;
        assert_eq!(restarts(&world).await, (Some(json!(count)), true));
    }
}

/// A proxy with an agent that never ends its turn, until `stop` fires.
async fn proxy(sockets: RunnerSockets, runner: Runner, stop: CancellationToken) {
    let (server, mut control) = pipe();
    let (served, machine) = (sockets.clone(), shown(&runner));
    tokio::spawn(async move { served.serve_control(&machine, server).await });
    say(&mut control, json!({"id": "register", "method": "_proxy/register", "params": {"workspace": "/w"}})).await;
    let mut known: Option<String> = None;
    let mut data: Option<BoxSocket> = None;
    loop {
        let agent = async {
            match &mut data {
                Some(data) => data.next().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = stop.cancelled() => return,
            message = control.next() => {
                let Some(Frame::Text(text)) = message else { continue };
                let ask: Value = serde_json::from_str(&text).unwrap();
                if ask["method"] != "_proxy/open" {
                    if ask["method"].is_string() {
                        say(&mut control, json!({"id": ask["id"], "result": {}})).await;
                    }
                    continue;
                }
                let id = ask["params"]["connection_id"].as_str().unwrap().to_owned();
                if ask["params"]["resume"] == true && known.as_ref() != Some(&id) {
                    let error = json!({"code": -32602, "message": format!("unknown connection {id}")});
                    say(&mut control, json!({"id": ask["id"], "error": error})).await;
                    continue;
                }
                say(&mut control, json!({"id": ask["id"], "result": {"connection_id": id}})).await;
                let (server, ours) = pipe();
                sockets.serve_data(&shown(&runner), &id, server).await;
                (known, data) = (Some(id), Some(ours));
            }
            frame = agent => {
                let Some(Frame::Text(text)) = frame else {
                    data = None;
                    continue;
                };
                let request: Value = serde_json::from_str(&text).unwrap();
                if request["method"] != "session/prompt" {
                    let answer = json!({"id": request["id"], "result": {"sessionId": "s"}});
                    say(data.as_mut().unwrap(), answer).await;
                }
            }
        }
    }
}

/// From the machine that dies to what the step says and the owner sees.
#[tokio::test(start_paused = true)]
async fn a_step_whose_machine_restarts_says_so_and_is_counted() {
    let bench = Bench::new().await;
    let world = world_of(bench.store.clone(), Arc::new(bench.store.repository::<RunnerEnrollment>()), "http://x");
    let runner = add(&world, json!({"id": "box", "name": "box"})).await;
    let wait = Duration::from_secs(20);
    let runtime =
        RunnerRuntime::new(bench.desk.clone(), world.hub.clone(), world.hub.runners.clone(), "http://c", wait);
    let first = CancellationToken::new();
    tokio::spawn(proxy(world.sockets.clone(), runner.clone(), first.clone()));
    assert!(world.hub.wait_here("box", wait).await);

    let agent = agent_with("a", json!({"protocol": "acp", "default_runtime": "runner", "runner_id": "box"}));
    let task: AgentTask = bench.task("t", "coder", agent).await;
    let restart = async {
        while bench.record("t").await.acp.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        first.cancel();
        tokio::spawn(proxy(world.sockets.clone(), runner.clone(), CancellationToken::new()));
    };
    let (ended, ()) = tokio::join!(runtime.launch(task, CancellationToken::new()), restart);
    let error = match ended {
        Ok(Launched::Finished(_)) => panic!("finished"),
        Ok(_) => panic!("goes on"),
        Err(error) => error.to_string(),
    };
    let said =
        "[step 'coder'] agent 'a': the runner restarted while the agent was working; what the agent was doing is \
         lost. A frequent cause is running out of memory, so do not repeat the same heavy command: build or \
         test less at once (runner box: unknown connection ";
    assert!(error.starts_with(said), "{error}");
    let stored = world.hub.runners.get("box").await.unwrap().unwrap();
    assert_eq!(stored.restarts_while_working, 1);
    assert!(stored.last_restart_while_working.is_some());
}

/// The network fails while the agent works; the proxy keeps it.
#[tokio::test(start_paused = true)]
async fn a_resumed_connection_is_not_counted() {
    let world = world();
    let (runner, _old, dial) = opened(&world).await;
    let mut machine = connect(&world, &runner, json!({})).await;
    resumed(&world, &runner, &mut machine, &dial).await;
    assert_eq!(restarts(&world).await, (None, false));
}

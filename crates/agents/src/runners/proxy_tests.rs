//! Against a real acp-web-proxy. Needs node and a built checkout of it:
//! `ACP_PROXY_DIR=<checkout> cargo test -p carrier-agents real_proxy -- --ignored`

use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll as Step};
use std::time::Duration;

use carrier_core::ports::{AgentRuntime, AgentTask, Launched};
use carrier_core::{json, Error, Object, Result};
use carrier_net::{HttpClient, HttpOptions};
use futures::{Sink, SinkExt, Stream, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::acp::transport::frames;
use crate::acp::{BoxSocket, Frame};
use crate::model::{Runner, TaskStatus};
use crate::runtimes::RunnerRuntime;
use crate::testing::{agent_with, Bench};

/// The two runner routes of a carrier that can be replaced while machines
/// stay connected to its address.
#[derive(Clone)]
struct Routes {
    sockets: Arc<Mutex<RunnerSockets>>,
    /// Drops the data sockets open now, as a failing network does.
    cut: Arc<Mutex<CancellationToken>>,
}

impl Routes {
    async fn serve(self, listener: TcpListener) {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(self.clone().answer(stream));
        }
    }

    async fn answer(self, stream: TcpStream) {
        let (mut path, mut authorization) = (String::new(), None);
        #[allow(clippy::result_large_err)]
        let read = |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
            path = request.uri().path().to_owned();
            authorization = request.headers().get("authorization").and_then(|v| v.to_str().ok()).map(str::to_owned);
            Ok(response)
        };
        let Ok(socket) = tokio_tungstenite::accept_hdr_async(stream, read).await else { return };
        let sockets = self.sockets.lock().unwrap().clone();
        let Ok(runner) = sockets.authenticate(authorization.as_deref()).await else {
            let mut socket = frames(socket);
            let _ = socket.send(Frame::Close { code: 4403, reason: "revoked".into() }).await;
            return;
        };
        match path.strip_prefix("/connect/connections/") {
            Some(id) => {
                let cut = self.cut.lock().unwrap().clone();
                let (sink, stream) = frames(socket).split();
                let stream = stream.take_until(cut.cancelled_owned());
                sockets.serve_data(&runner, id, Box::new(Joined(sink, Box::pin(stream)))).await;
            }
            None => sockets.serve_control(&runner, frames(socket)).await,
        }
    }

    fn cut(&self) {
        std::mem::take(&mut *self.cut.lock().unwrap()).cancel();
    }
}

type Outgoing = futures::stream::SplitSink<BoxSocket, Frame>;
type Incoming = Pin<Box<dyn Stream<Item = Frame> + Send>>;

/// The halves of a socket as one again.
struct Joined(Outgoing, Incoming);

impl Stream for Joined {
    type Item = Frame;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Step<Option<Frame>> {
        self.1.as_mut().poll_next(cx)
    }
}

impl Sink<Frame> for Joined {
    type Error = Error;
    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Step<Result<(), Error>> {
        Pin::new(&mut self.0).poll_ready(cx)
    }
    fn start_send(mut self: Pin<&mut Self>, frame: Frame) -> Result<(), Error> {
        Pin::new(&mut self.0).start_send(frame)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Step<Result<(), Error>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Step<Result<(), Error>> {
        Pin::new(&mut self.0).poll_close(cx)
    }
}

/// One carrier process: its hub and what uses it.
struct Carrier {
    hub: Arc<RunnerHub>,
    runtime: RunnerRuntime,
    sockets: RunnerSockets,
}

fn carrier(bench: &Bench, name: &str) -> Carrier {
    let hub = Arc::new(RunnerHub::new(name, bench.runners.clone(), Arc::new(bench.store.leases())));
    let client = HttpClient::trusted(HttpOptions::default()).unwrap();
    let mut updates =
        ProxyUpdates::new(hub.clone(), Arc::new(bench.store.repository::<RunnerSetting>()), client, "o/proxy");
    updates.api = "http://127.0.0.1:1".into();
    let wait = Duration::from_secs(20);
    let runtime =
        RunnerRuntime::new(bench.desk.clone(), hub.clone(), bench.runners.clone(), "http://127.0.0.1:1", wait);
    Carrier {
        sockets: RunnerSockets::new(
            hub.clone(),
            Arc::new(updates),
            RunnerWorkspaces::new(hub.clone(), bench.desk.runs.clone()),
        ),
        hub,
        runtime,
    }
}

/// Run a task whose step has its own id, waiting as often as it says.
async fn work(carrier: &Carrier, bench: &Bench, id: &str, prompt: &str) -> Result<Launched> {
    let agent = agent_with("a", json!({"protocol": "acp", "default_runtime": "runner", "runner_id": "box"}));
    loop {
        let task = AgentTask { prompt: prompt.into(), ..bench.task(id, id, agent.clone()).await };
        match carrier.runtime.launch(task, CancellationToken::new()).await? {
            Launched::Again { after } => tokio::time::sleep(after).await,
            done => return Ok(done),
        }
    }
}

async fn output(launched: Result<Launched>) -> Object {
    match launched.unwrap() {
        Launched::Finished(output) => output.fields,
        _ => panic!("not finished"),
    }
}

/// Returns while the agent works on its prompt.
async fn mid_turn(bench: &Bench, id: &str) {
    loop {
        // `select!` may ask before the task has a record.
        let record = bench.desk.tasks.get(id).await.unwrap();
        if record.is_some_and(|record| record.acp.is_some()) {
            return tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs node and a built acp-web-proxy in ACP_PROXY_DIR"]
async fn real_proxy() {
    let proxy = std::path::PathBuf::from(std::env::var("ACP_PROXY_DIR").expect("ACP_PROXY_DIR"));
    let bench = Bench::new().await;
    let runner = json!({"id": "box", "name": "box", "secret_hash": hash("secret")});
    bench.runners.put(&serde_json::from_value::<Runner>(runner).unwrap()).await.unwrap();
    let first = carrier(&bench, "one");
    let routes = Routes { sockets: Arc::new(Mutex::new(first.sockets.clone())), cut: Arc::default() };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(routes.clone().serve(listener));

    let dir = std::env::temp_dir().join(format!("carrier-proxy-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(dir.join("work")).unwrap();
    let config = json!({
        "listen": null,
        "agents": { "fake": { "command": ["node", proxy.join("test/fixtures/fake-agent.mjs")] } },
        "state_dir": dir.join("state"), "workspace_root": dir.join("work"), "workspace_autoclean_days": 30,
        "dial": { "url": format!("ws://127.0.0.1:{port}/connect"), "runner_id": "box", "token": "box.secret", "reconnect_s": 0.1 },
    });
    std::fs::write(dir.join("proxy.json"), config.to_string()).unwrap();
    let process = tokio::process::Command::new("node")
        .arg(proxy.join("dist/cli.js"))
        .arg("--config")
        .arg(dir.join("proxy.json"))
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    assert!(first.hub.wait_here("box", Duration::from_secs(20)).await);

    // A whole task, with a permission request.
    let done = output(work(&first, &bench, "t1", "chunks=3 ask").await).await;
    assert_eq!(done["result"], "c0c1c2perm:ok");
    let run = bench.desk.runs.get("r").await.unwrap().unwrap();
    let workspace = std::path::PathBuf::from(&run.runner_workspaces[0].dir);
    assert_eq!(workspace, dir.join("work").join("r"));
    assert!(workspace.is_dir());
    let keep = json!({ "dirs": [run.runner_workspaces[0].dir] });
    let kept = first.hub.call("box", "_proxy/keep_workspaces", keep).await.unwrap();
    assert_eq!(kept, json!({ "kept": 1 }));

    // The network fails in the middle of a turn.
    let (done, ()) = tokio::join!(work(&first, &bench, "t2", "chunks=5 slow"), async {
        mid_turn(&bench, "t2").await;
        routes.cut();
    });
    assert_eq!(output(done).await["result"], "c0c1c2c3c4");

    // An agent that dies fails its step.
    let error = work(&first, &bench, "t3", "crash").await.err().unwrap().to_string();
    assert!(error.starts_with("[step 't3'] agent 'a': "), "{error}");

    // Two at once on one machine.
    let (one, two) =
        tokio::join!(work(&first, &bench, "t5", "chunks=4 slow"), work(&first, &bench, "t6", "chunks=2 ask"));
    assert_eq!(
        (output(one).await["result"].clone(), output(two).await["result"].clone()),
        ("c0c1c2c3".into(), "c0c1perm:ok".into())
    );

    // Carrier restarts in the middle of a turn.
    tokio::select! {
        _ = work(&first, &bench, "t4", "chunks=4 slow") => panic!("too fast"),
        () = mid_turn(&bench, "t4") => {}
    }
    let second = carrier(&bench, "two");
    *routes.sockets.lock().unwrap() = second.sockets.clone();
    first.hub.retire();
    assert_eq!(output(work(&second, &bench, "t4", "never sent again").await).await["result"], "c0c1c2c3");
    assert_eq!(bench.desk.tasks.get("t4").await.unwrap().unwrap().status, TaskStatus::Finished);

    // The run is over: the machine removes its directory.
    let run = bench.desk.runs.get("r").await.unwrap().unwrap();
    let workspaces = RunnerWorkspaces::new(second.hub.clone(), Arc::clone(&bench.desk.runs));
    assert_eq!(workspaces.remove(&run, true).await, 1);
    assert!(!workspace.exists());
    assert!(bench.desk.runs.get("r").await.unwrap().unwrap().runner_workspaces.is_empty());

    // The machine is disconnected for good while an agent works on it.
    let revoked = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(work(&second, &bench, "t7", "chunks=200 slow"), async {
            mid_turn(&bench, "t7").await;
            bench.runners.delete("box").await.unwrap();
            second.hub.revoke("box");
        })
    });
    let (ended, ()) = revoked.await.expect("the step ends with its machine");
    let error = ended.err().unwrap().to_string();
    assert!(error.contains("was disconnected in carrier"), "{error}");
    assert_eq!(bench.record("t7").await.status, TaskStatus::Failed);
    // Its credential opens nothing any more.
    assert!(!second.hub.wait_here("box", Duration::from_secs(2)).await);
    drop(process);
    let _ = std::fs::remove_dir_all(dir);
}

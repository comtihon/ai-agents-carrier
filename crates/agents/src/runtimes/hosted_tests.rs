use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use carrier_core::model::RunStatus;
use carrier_core::{json, Object, Value};
use carrier_net::test_server::TestServer;
use carrier_net::{HttpClient, HttpOptions};

use super::*;
use crate::model::{AgentSession, AgentTaskRecord, TaskStatus};
use crate::runtimes::LaunchOptions;
use crate::testing::{agent_with, Bench};

/// A host whose only server is there already.
struct Shelf {
    url: String,
    /// Fail to start, quoting what the server was to be started with.
    broken: bool,
    /// Fail to clean up, once.
    stuck: Mutex<bool>,
    /// Another server, which an earlier step of the run has used.
    warm: Mutex<Option<String>>,
    /// What the server was started with.
    env: Mutex<BTreeMap<String, String>>,
    /// `start`, `stop`, `finished`, `cleanup`, in order.
    calls: Mutex<Vec<&'static str>>,
}

#[async_trait]
impl AgentHost for Shelf {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Docker
    }
    fn callback_url(&self) -> String {
        "http://carrier".into()
    }
    async fn running(&self, _: Place<'_>) -> Option<Server> {
        let warm = self.warm.lock().unwrap().take()?;
        Some(Server { url: warm, name: "warm".into() })
    }
    async fn start(&self, task: HostTask<'_>) -> Result<Server> {
        self.calls.lock().unwrap().push("start");
        if self.broken {
            return Err(Error::Upstream(format!("cannot run {:?}", task.env)));
        }
        *self.env.lock().unwrap() = task.env;
        Ok(Server { url: self.url.clone(), name: "shelf".into() })
    }
    async fn variable(&self, _: Place<'_>, name: &str) -> Option<String> {
        self.env.lock().unwrap().get(name).cloned()
    }
    async fn stop(&self, _: Place<'_>) {
        self.calls.lock().unwrap().push("stop");
    }
    async fn finished(&self, place: Place<'_>, _: &str) {
        assert_eq!(place.server, Some("shelf"));
        self.calls.lock().unwrap().push("finished");
    }
    async fn cleanup(&self, _: &str) -> Result<()> {
        self.calls.lock().unwrap().push("cleanup");
        if std::mem::take(&mut *self.stuck.lock().unwrap()) {
            return Err(Error::Unavailable("no daemon".into()));
        }
        Ok(())
    }
}

struct Trial {
    bench: Bench,
    server: TestServer,
    host: Arc<Shelf>,
    runtime: HostedRuntime,
}

/// An agent server that answers its polls with `polls`, then with 500.
async fn trial(polls: impl IntoIterator<Item = Value>) -> Trial {
    trial_on(polls, false).await
}

async fn trial_on(polls: impl IntoIterator<Item = Value>, broken: bool) -> Trial {
    let polls = Mutex::new(polls.into_iter().collect::<VecDeque<_>>());
    let server = TestServer::with(move |request| {
        if !request.starts_with("GET /poll") {
            return (200, json!({}));
        }
        polls.lock().unwrap().pop_front().map_or((500, json!({})), |poll| (200, poll))
    })
    .await;
    let bench = Bench::new().await;
    let record = AgentTaskRecord { id: "t1".into(), run_id: "r".into(), step_id: "s".into(), ..Default::default() };
    bench.desk.tasks.insert(&record).await.unwrap();
    let host = Arc::new(Shelf {
        url: server.url(),
        broken,
        stuck: Mutex::default(),
        warm: Mutex::default(),
        env: Mutex::default(),
        calls: Mutex::default(),
    });
    let http = AgentHttp::new(HttpClient::trusted(HttpOptions::default()).unwrap());
    let polling = Polling { interval: Duration::from_millis(1), max_loops: 3 };
    let runtime = HostedRuntime::new(bench.desk.clone(), host.clone(), http, polling);
    Trial { bench, server, host, runtime }
}

fn task(recovered: bool, env: &[(&str, &str)]) -> AgentTask {
    let input = json!({ "request": "go" });
    let options = LaunchOptions {
        task_id: "t1".into(),
        input: input.as_object().unwrap().clone(),
        recovered,
        ..LaunchOptions::default()
    };
    AgentTask {
        run_id: "r".into(),
        step_id: "s".into(),
        agent: agent_with("a", json!({})),
        prompt: "go".into(),
        system_prompt: String::new(),
        mcp_servers: Vec::new(),
        env: env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
        resume_from: None,
        options: options.into_options(),
    }
}

impl Trial {
    async fn once(&self, recovered: bool) -> Result<Launched> {
        self.runtime.launch(task(recovered, &[]), CancellationToken::new()).await
    }

    /// Launch, and again as often as the runtime asks for it.
    async fn launch(&self) -> Result<Object> {
        loop {
            match self.once(false).await? {
                Launched::Finished(output) => return Ok(output.fields),
                Launched::Again { after } => tokio::time::sleep(after).await,
                other => panic!("{other:?}"),
            }
        }
    }

    fn starts(&self) -> Vec<Value> {
        let requests = self.server.requests();
        let starts = requests.iter().filter(|r| r.starts_with("POST /start"));
        starts.map(|r| serde_json::from_str(r.split_once("\r\n\r\n").unwrap().1).unwrap()).collect()
    }

    fn calls(&self) -> Vec<&'static str> {
        self.host.calls.lock().unwrap().clone()
    }

    async fn record(&self) -> AgentTaskRecord {
        self.bench.desk.tasks.get("t1").await.unwrap().unwrap()
    }
}

fn last(content: Value) -> Value {
    json!({ "type": "final", "content": content })
}

#[tokio::test]
async fn a_task_from_start_to_output() {
    let line = |text: &str| json!({ "type": "progress", "content": { "message": text } });
    let trial = trial([
        json!({"status": "working", "outputs": [line("reading"), line("__token__:{}")]}),
        // The output may come before the agent says that it finished.
        json!({"status": "working", "outputs": [last(json!({"result": "done", "pr": 5}))]}),
        json!({"status": "finished", "outputs": []}),
    ])
    .await;
    assert_eq!(json!(trial.launch().await.unwrap()), json!({"result": "done", "pr": 5}));
    assert_eq!(trial.calls(), ["start", "finished"]);
    let starts = trial.starts();
    assert_eq!(starts.len(), 1);
    assert_eq!(
        (&starts[0]["run_id"], &starts[0]["task_id"], &starts[0]["input"], &starts[0]["callback_url"]),
        (&json!("r"), &json!("t1"), &json!({"request": "go"}), &json!("http://carrier"))
    );
    assert!(starts[0]["agent_config"].is_object());
    assert_eq!(trial.bench.state().await["_agent_progress_s"], json!(["reading"]));
    let record = trial.record().await;
    assert_eq!((record.status, record.agent_url), (TaskStatus::Finished, Some(trial.server.url())));
}

#[tokio::test]
async fn a_working_agent_is_taken_up_after_a_restart() {
    let trial = trial([json!({"status": "finished", "outputs": []})]).await;
    let mut record = trial.record().await;
    record.agent_url = Some(trial.server.url());
    record.server = Some("shelf".into());
    record.outputs = vec![last(json!({"result": "early"}))];
    trial.bench.desk.tasks.put(&record).await.unwrap();
    assert_eq!(trial.launch().await.unwrap()["result"], "early");
    assert_eq!(trial.calls(), ["finished"]);
    assert!(trial.starts().is_empty());
}

#[tokio::test]
async fn an_agent_that_lost_its_task_gets_it_again() {
    let idle = || json!({"status": "idle"});
    let trial = trial([idle(), json!({"status": "finished", "outputs": [last(json!("ok"))]})]).await;
    assert_eq!(trial.launch().await.unwrap()["result"], "ok");
    assert_eq!((trial.starts().len(), trial.record().await.loop_count), (2, 1));

    let trial = self::trial([idle(), idle(), idle()]).await;
    let error = trial.launch().await.unwrap_err().to_string();
    assert_eq!(error, "[step 's'] agent idle after 3 recovery attempts");
}

#[tokio::test]
async fn failures_remove_the_server() {
    for (polls, expected) in [
        (vec![json!({"status": "failed"})], "[step 's'] agent reported failure"),
        (
            vec![json!({"status": "failed", "outputs": [last(json!({"error": "no key"}))]})],
            "[step 's'] Agent error: no key",
        ),
        (vec![], "[step 's'] agent unreachable after 3 poll attempts"),
    ] {
        let trial = trial(polls).await;
        assert_eq!(trial.launch().await.unwrap_err().to_string(), expected);
        assert_eq!(trial.calls(), ["start", "stop"]);
        assert_eq!(trial.record().await.status, TaskStatus::Failed);
    }
}

#[tokio::test]
async fn a_pushed_output_ends_the_task() {
    let working = std::iter::repeat_with(|| json!({"status": "working"})).take(10_000);
    let trial = trial(working).await;
    let push = async {
        while trial.record().await.agent_url.is_none() {
            tokio::task::yield_now().await;
        }
        let pushed = |record: &mut AgentTaskRecord| {
            record.outputs.push(last(json!({"result": "pushed"})));
            record.status = TaskStatus::Finished;
            true
        };
        crate::model::edit(&*trial.bench.desk.tasks, "t1", pushed).await.unwrap();
    };
    let (output, ()) = tokio::join!(trial.launch(), push);
    assert_eq!(output.unwrap()["result"], "pushed");
}

#[tokio::test]
async fn a_stopped_run_leaves_the_agent_to_the_cleanup() {
    let trial = trial([]).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let job = task(false, &[]);
    assert!(trial.runtime.launch(job, cancel).await.is_err());
    assert_eq!(trial.record().await.status, TaskStatus::Working);
    // No server was started, so none is looked for.
    trial.runtime.cleanup("r").await.unwrap();
    assert!(trial.calls().is_empty());
    trial.once(false).await.unwrap();
    trial.runtime.cleanup("r").await.unwrap();
    assert_eq!(trial.calls(), ["start", "stop", "cleanup"]);
}

#[tokio::test]
async fn servers_are_looked_for_where_they_may_be() {
    let (here, elsewhere, url) = (RuntimeKind::Docker, RuntimeKind::K8s, || Some("http://x".to_owned()));
    let dialled = AgentSession { agent_url: url(), session_id: "s".into(), ..AgentSession::default() };
    let connected = AgentSession { runner_id: Some("m".into()), session_id: "s".into(), ..AgentSession::default() };
    for (host, agent_url, acp, looked) in [
        (Some(here), None, None, true),
        (Some(elsewhere), url(), None, false),
        // Another version does not say where it started the server.
        (None, url(), None, true),
        (None, None, Some(dialled), true),
        (None, None, Some(connected), false),
    ] {
        let trial = trial([]).await;
        let record = AgentTaskRecord { host, agent_url, acp, ..trial.record().await };
        trial.bench.desk.tasks.put(&record).await.unwrap();
        trial.runtime.cleanup("r").await.unwrap();
        assert_eq!(!trial.calls().is_empty(), looked, "{record:?}");
        trial.runtime.cleanup("another run").await.unwrap();
        assert!(trial.calls().len() <= 1);
    }
}

#[tokio::test]
async fn servers_a_run_left_behind_are_removed_later() {
    let trial = trial([]).await;
    let (runs, tasks) = (&trial.bench.desk.runs, &trial.bench.desk.tasks);
    for (id, status) in [("over", RunStatus::Failed), ("live", RunStatus::Running)] {
        runs.create(&Run { status, ..Run::new(id, "w", "") }).await.unwrap();
    }
    for run_id in ["deleted", "live", "over"] {
        let host = Some(RuntimeKind::Docker);
        let record = AgentTaskRecord { id: run_id.into(), run_id: run_id.into(), host, ..Default::default() };
        tasks.insert(&record).await.unwrap();
    }
    let (now, later) = (Utc::now(), Utc::now() + TimeDelta::hours(1));
    *trial.host.stuck.lock().unwrap() = true;
    assert_eq!(trial.runtime.sweep(now).await.unwrap(), 0, "the host did not answer, and one run just ended");
    assert_eq!(trial.runtime.sweep(now).await.unwrap(), 1, "tried again");
    assert_eq!(trial.runtime.sweep(later).await.unwrap(), 1);
    assert_eq!(trial.runtime.sweep(later).await.unwrap(), 0);
    assert_eq!(trial.calls().len(), 3);
    assert!(!tasks.get("live").await.unwrap().unwrap().cleaned);
}

/// How often the server was asked how it is doing.
fn polled(trial: &Trial) -> usize {
    trial.server.requests().iter().filter(|r| r.starts_with("GET /poll")).count()
}

#[tokio::test]
async fn between_two_looks_nothing_is_held() {
    let trial =
        trial([json!({"status": "working"}), json!({"status": "finished", "outputs": [last(json!("ok"))]})]).await;
    assert!(matches!(trial.once(false).await.unwrap(), Launched::Again { .. }));
    assert_eq!((trial.starts().len(), polled(&trial)), (1, 0));
    // A look needs neither prompt nor credentials, and polls once.
    let look = || trial.runtime.look(task(false, &[]), CancellationToken::new());
    assert!(matches!(look().await.unwrap(), Some(Launched::Again { .. })));
    assert_eq!(polled(&trial), 1);
    assert!(matches!(look().await.unwrap(), Some(Launched::Finished(_))));
    assert_eq!((trial.starts().len(), trial.calls()), (1, vec!["start", "finished"]));
}

#[tokio::test]
async fn a_look_leaves_what_needs_the_whole_task_to_the_launch() {
    let idle = || json!({"status": "idle"});
    let trial = trial([idle(), idle()]).await;
    let look = || trial.runtime.look(task(false, &[]), CancellationToken::new());
    assert!(look().await.unwrap().is_none());
    trial.once(false).await.unwrap();
    assert!(look().await.unwrap().is_none(), "the agent lost its task");
    assert_eq!(trial.starts().len(), 1);
}

#[tokio::test]
async fn an_agent_is_not_given_its_task_twice() {
    for (poll, starts) in [(json!({"status": "working"}), 0), (json!({"status": "finished"}), 1), (json!({}), 1)] {
        let trial = trial([poll.clone()]).await;
        // Cut off while the task was handed over.
        let mut record = trial.record().await;
        (record.server, record.handed_over) = (Some("shelf".into()), true);
        trial.bench.desk.tasks.put(&record).await.unwrap();
        trial.once(true).await.unwrap();
        assert_eq!(trial.starts().len(), starts, "{poll}");
    }
}

/// As pi-cloud-agent answers `/start` and `/poll` of a run it knows.
#[tokio::test]
async fn a_warm_server_does_not_answer_for_the_step_before() {
    let earlier = TestServer::with(|request| {
        let told = json!({"run_id": "r", "status": "already_processed"});
        let output = json!({"run_id": "r", "status": "finished", "outputs": [last(json!("of the step before"))]});
        (200, if request.starts_with("POST /start") { told } else { output })
    })
    .await;
    let trial = trial([json!({"status": "finished", "outputs": [last(json!("own"))]})]).await;
    *trial.host.warm.lock().unwrap() = Some(earlier.url());
    assert_eq!(trial.launch().await.unwrap()["result"], "own");
    assert_eq!((trial.calls(), trial.starts().len()), (vec!["stop", "start", "finished"], 1));
}

#[tokio::test]
async fn an_output_that_is_sent_with_every_poll_is_kept_once() {
    let again = || json!({"status": "working", "outputs": [last(json!("ok"))]});
    let trial = trial([again(), again(), json!({"status": "finished", "outputs": [last(json!("ok"))]})]).await;
    assert_eq!(trial.launch().await.unwrap()["result"], "ok");
    assert_eq!(trial.record().await.outputs.len(), 1);
}

#[tokio::test]
async fn a_server_is_given_back_once() {
    let trial = trial([]).await;
    let mut record = trial.record().await;
    record.server = Some("shelf".into());
    (record.status, record.outputs) = (TaskStatus::Finished, vec![last(json!("pushed"))]);
    trial.bench.desk.tasks.put(&record).await.unwrap();
    for _ in 0..2 {
        assert_eq!(trial.launch().await.unwrap()["result"], "pushed");
    }
    assert_eq!(trial.calls(), ["finished"]);
}

#[tokio::test]
async fn what_a_server_was_started_with_is_not_in_the_error() {
    let trial = trial_on([], true).await;
    let env = [("KEY", "sk-very-secret"), ("DEBUG", "1")];
    let error = trial.runtime.launch(task(false, &env), CancellationToken::new()).await.unwrap_err().to_string();
    assert_eq!(error, "[step 's'] cannot run {\"DEBUG\": \"1\", \"KEY\": \"[REDACTED]\"}");
}

#[tokio::test]
async fn the_proxy_token_is_read_back_from_the_server() {
    let trial = trial([]).await;
    let job = trial.bench.desk.assignment(task(false, &[])).unwrap();
    assert!(trial.runtime.find(&job, None).await.is_none(), "no server, no token");
    let started = Site::start(&trial.runtime, &job).await.unwrap();
    let found = trial.runtime.find(&job, started.agent_url.clone()).await.unwrap();
    assert!(found.token.is_some());
    assert_eq!((found.agent_url, found.token), (started.agent_url, started.token));
}

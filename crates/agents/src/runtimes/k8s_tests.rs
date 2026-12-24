use std::sync::Mutex;

use carrier_core::model::{Run, RunStatus};
use carrier_net::HttpClient;
use carrier_store::memory::MemoryStore;

use super::super::helm::Output;
use super::super::Volume;
use super::*;
use crate::testing::agent_with;

type Calls = Arc<Mutex<Vec<String>>>;

/// Answers each `helm` command with what was scripted for its first word.
struct FakeHelm {
    calls: Calls,
    answers: Mutex<Vec<(&'static str, Output)>>,
}

#[async_trait]
impl Helm for FakeHelm {
    async fn run(&self, args: Vec<String>, stdin: Option<&str>) -> Result<Output> {
        self.calls.lock().unwrap().push(args.join(" "));
        assert_eq!(stdin.is_some(), args[0] == "registry");
        let mut answers = self.answers.lock().unwrap();
        let scripted = answers.iter().position(|(command, _)| *command == args[0]);
        Ok(scripted.map_or(Output { ok: true, ..Output::default() }, |at| answers.remove(at).1))
    }
}

struct FakeCluster {
    calls: Calls,
    pod: Option<&'static str>,
}

#[async_trait]
impl Cluster for FakeCluster {
    async fn pod_status(&self, _: &str) -> Result<Option<String>> {
        Ok(self.pod.map(str::to_owned))
    }
    async fn unlock(&self, release: &str) -> Result<()> {
        self.calls.lock().unwrap().push(format!("unlock {release}"));
        Ok(())
    }
    async fn create_claim(&self, name: &str) -> Result<()> {
        self.calls.lock().unwrap().push(format!("create {name}"));
        Ok(())
    }
    async fn delete_claim(&self, name: &str) -> Result<()> {
        self.calls.lock().unwrap().push(format!("delete {name}"));
        Ok(())
    }
}

fn failure(stderr: &str) -> Output {
    Output { ok: false, stdout: String::new(), stderr: stderr.into() }
}

fn host(answers: Vec<(&'static str, Output)>, pod: Option<&'static str>) -> (K8sHost, Calls, MemoryStore) {
    let store = MemoryStore::new();
    let calls = Calls::default();
    let config = K8sConfig {
        namespace: "agents".into(),
        callback_url: "http://carrier".into(),
        service_account: Some("runner".into()),
        identity_audience: Some("carrier".into()),
        policy: HelmPolicy { charts: vec!["oci://ok/*".into()], ..HelmPolicy::default() },
    };
    let host = K8sHost {
        config,
        http: AgentHttp::new(HttpClient::trusted(Default::default()).unwrap()),
        tokens: None,
        warm: Arc::new(store.repository::<WarmPod>()),
        volumes: Arc::new(store.repository::<PvcLease>()),
        runs: Arc::new(store.runs()),
        helm: Box::new(FakeHelm { calls: Arc::clone(&calls), answers: Mutex::new(answers) }),
        cluster: Box::new(FakeCluster { calls: Arc::clone(&calls), pod }),
    };
    (host, calls, store)
}

const PLACE: Place<'static> = Place { run_id: "0123456789abcdef", task_id: "t", agent_id: "coder", server: None };

#[tokio::test]
async fn only_listed_charts_are_deployed() {
    let (host, calls, _) = host(vec![], None);
    for (agent, expected) in [
        (json!({}), "has no helm_chart configured"),
        (json!({ "helm_chart": "oci://evil/x" }), "is not in AGENT_HELM_CHART_ALLOWLIST"),
        (json!({ "helm_chart": "oci://ok/../evil/x" }), "is not in AGENT_HELM_CHART_ALLOWLIST"),
        (json!({ "helm_chart": "--post-renderer=x" }), "is an option of helm"),
    ] {
        let agent = agent_with("coder", agent);
        let task =
            HostTask { place: PLACE, agent: &agent, env: Default::default(), health_timeout: None, volume: None };
        let error = host.start(task).await.unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_agents_own_values_cannot_override_carriers() {
    let (host, _, _) = host(vec![], None);
    let agent = agent_with(
        "coder",
        json!({ "helm_values": { "replicas": 1, "serviceAccount.name": "admin", "agentIdentity.enabled": false } }),
    );
    let volume = Volume { mount_point: "/w".into(), name: None, ttl: None };
    let env = [("TOKEN".to_owned(), "x".to_owned())].into();
    let task = HostTask { place: PLACE, agent: &agent, env, health_timeout: None, volume: Some(&volume) };
    assert_eq!(
        host.values(&task, Some("c")).join(" "),
        "--set replicas=1 --set agentIdentity.enabled=false --set serviceAccount.create=false --set \
         serviceAccount.name=runner --set agentIdentity.enabled=true --set-string agentIdentity.audience=carrier \
         --set-string env.TOKEN=x --set env.AGENT_PORT=8000 --set env.BACKEND_CALLBACK_URL=http://carrier --set \
         env.RUN_ID=0123456789abcdef --set-json \
         volumes=[{\"name\":\"pvc-vol\",\"persistentVolumeClaim\":{\"claimName\":\"c\"}}] --set-json \
         volumeMounts=[{\"name\":\"pvc-vol\",\"mountPath\":\"/w\"}]"
    );
}

#[tokio::test(start_paused = true)]
async fn a_locked_release_is_unlocked_and_tried_again() {
    let locked = || ("upgrade", failure("another operation (install) is in progress"));
    let (host, calls, _) = host(vec![locked(), ("rollback", failure("no revision")), locked()], None);
    assert!(!host.deploy("rel", arguments(["upgrade"])).await.unwrap());
    let rollback = "rollback rel -n agents --wait=false";
    assert_eq!(*calls.lock().unwrap(), ["upgrade", rollback, "unlock rel", "upgrade", rollback, "upgrade"]);
}

#[tokio::test]
async fn a_slow_release_fails_only_when_its_pod_is_hopeless() {
    for (pod, slow) in [(Some("Pending"), true), (Some("ImagePullBackOff"), false), (None, false)] {
        let (host, _, _) = host(vec![("upgrade", failure("context deadline exceeded"))], pod);
        let result = host.deploy("rel", arguments(["upgrade"])).await;
        assert_eq!(result.is_ok_and(|slow| slow), slow, "{pod:?}");
    }
    let (host, _, _) = host(vec![("upgrade", failure("chart not found"))], None);
    let error = host.deploy("rel", arguments(["upgrade"])).await.unwrap_err().to_string();
    assert_eq!(error, "K8sRuntime: helm upgrade failed for release 'rel':\nchart not found");
}

#[tokio::test]
async fn the_service_is_named_by_the_manifest() {
    let manifest = "---\nkind: ConfigMap\nmetadata:\n  name: cfg\n---\nkind: Service\nmetadata:\n  name: svc\n";
    let answer = Output { ok: true, stdout: manifest.into(), stderr: String::new() };
    let (host, _, _) = host(vec![("get", answer)], None);
    assert_eq!(host.service_url("rel").await, "http://svc.agents.svc.cluster.local:8000");
    assert_eq!(host.service_url("rel").await, "http://rel.agents.svc.cluster.local:8000");
}

#[tokio::test]
async fn housekeeping_removes_what_nobody_needs() {
    let (host, calls, _store) = host(vec![], None);
    let now = Utc::now();
    for (id, status) in [("live", RunStatus::Running), ("over", RunStatus::Completed)] {
        host.runs.create(&Run { status, ..Run::new(id, "w", "") }).await.unwrap();
        host.finished(Place { run_id: id, ..PLACE }, "http://x").await;
    }
    for (id, hours) in [("old", -1), ("new", 1)] {
        let lease = PvcLease {
            id: id.into(),
            namespace: "agents".into(),
            run_id: "live".into(),
            expires_at: now + chrono::Duration::hours(hours),
            created_at: now,
        };
        host.volumes.put(&lease).await.unwrap();
    }
    let host = Arc::new(host);
    assert_eq!(host.expire_warm_pods().await.unwrap(), 1);
    assert_eq!(AgentVolumes(Arc::clone(&host)).run(Object::new()).await.unwrap(), json!({ "removed": 1 }));
    let over = release_name(Place { run_id: "over", ..PLACE });
    assert_eq!(*calls.lock().unwrap(), [format!("uninstall {over} -n agents"), "delete old".into()]);
    assert_eq!(host.warm.list().await.unwrap().len(), 1);

    host.cleanup("live").await.unwrap();
    assert!(host.warm.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_release_that_stays_is_told() {
    let listed = Output { ok: true, stdout: json!([{ "name": "agent-a-b-c" }]).to_string(), ..Output::default() };
    let refused = Output { ok: false, stderr: "Kubernetes cluster unreachable".into(), ..Output::default() };
    let (host, _, _) = host(vec![("list", listed), ("uninstall", refused)], None);
    let error = host.cleanup("r").await.unwrap_err().to_string();
    assert_eq!(error, "K8sRuntime: could not remove agent-a-b-c");
}

#[test]
fn every_task_has_a_release_that_the_clean_up_finds() {
    let cleaned = regex::Regex::new("^agent-.*-01234567$").unwrap();
    let long = Place { agent_id: "My_Very.Long-Agent-Name-Indeed", ..PLACE };
    let (one, other) = (release_name(PLACE), release_name(Place { task_id: "u", ..PLACE }));
    assert_ne!(one, other);
    for name in [&one, &other, &release_name(long), "agent-coder-01234567"] {
        assert!(cleaned.is_match(name) && name.len() <= 53, "{name}");
        assert!(name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'), "{name}");
    }
    assert_eq!(release_name(PLACE), one, "a step that starts over replaces its own release");
    assert_eq!(release_name(Place { server: Some("agent-coder-01234567"), ..PLACE }), "agent-coder-01234567");
}

#[tokio::test]
async fn a_variable_cannot_set_other_values() {
    let (host, _, _) = host(vec![], None);
    let agent = agent_with("coder", json!({}));
    let env = [("X".to_owned(), "a,serviceAccount.name=admin\\".to_owned())].into();
    let task = HostTask { place: PLACE, agent: &agent, env, health_timeout: None, volume: None };
    let values = host.values(&task, None);
    assert!(values.contains(&r"env.X=a\,serviceAccount\.name\=admin\\".to_owned()), "{values:?}");
}

#[tokio::test]
async fn parallel_steps_never_get_the_same_warm_pod() {
    let server = carrier_net::test_server::TestServer::with(|_| (200, json!({}))).await;
    let (host, calls, _) = host(vec![], None);
    let places = ["t1", "t2"].map(|task_id| Place { task_id, ..PLACE });
    for place in places {
        host.finished(place, &server.url()).await;
    }
    // One that another version left.
    let mut old = host.warm.list().await.unwrap().remove(0);
    (old.id, old.release_name) = ("0123456789abcdef|coder".into(), "agent-coder-01234567".into());
    host.warm.put(&old).await.unwrap();
    let place = |task_id| Place { task_id, ..PLACE };
    let (a, b, c) = tokio::join!(host.running(place("t3")), host.running(place("t4")), host.running(place("t5")));
    let mut names = [a, b, c].map(|server| server.unwrap().name);
    names.sort();
    let mut expected = [release_name(places[0]), release_name(places[1]), old.release_name];
    expected.sort();
    assert_eq!(names, expected);
    assert_eq!(host.running(place("t6")).await, None);
    assert_eq!(host.running(Place { agent_id: "code", ..PLACE }).await, None);
    // Whoever has it also gives it back, and is the one it answers to.
    let taken = Place { server: Some(&names[0]), ..place("t3") };
    let Binding::Pod { release, .. } = host.binding(taken) else { panic!() };
    assert_eq!(release, names[0]);
    host.stop(taken).await;
    assert_eq!(*calls.lock().unwrap(), [format!("uninstall {} -n agents", names[0])]);
}

#[tokio::test]
async fn variables_are_read_from_the_release() {
    let stored = Output { ok: true, stdout: json!({"env": {"T": "secret"}}).to_string(), stderr: String::new() };
    let (host, calls, _) = host(vec![("get", stored), ("get", failure("release: not found"))], None);
    assert_eq!(host.variable(PLACE, "T").await.as_deref(), Some("secret"));
    assert_eq!(host.variable(PLACE, "T").await, None);
    let get = format!("get values {} -n agents -o json", release_name(PLACE));
    assert_eq!(calls.lock().unwrap()[0], get);
}

/// The values of a `helm` command line, as Helm reads them.
fn values_of(args: &[String]) -> std::collections::BTreeMap<String, String> {
    let mut values = std::collections::BTreeMap::new();
    for pair in args.windows(2).filter(|pair| pair[0].starts_with("--set")) {
        if pair[0] == "--set-json" {
            let (key, json) = pair[1].split_once('=').unwrap();
            let json: Value = serde_json::from_str(json).unwrap();
            values.insert(key.to_owned(), json.to_string());
            continue;
        }
        let mut rest = pair[1].chars().peekable();
        while rest.peek().is_some() {
            let mut read = |end: char| {
                let mut text = String::new();
                while let Some(c) = rest.next().filter(|c| *c != end) {
                    text.push(if c == '\\' { rest.next().unwrap() } else { c });
                }
                text
            };
            let key = read('=');
            values.insert(key, read(','));
        }
    }
    values
}

/// Differs in the release's name, which has the task in it, so that parallel
/// steps with one agent get a pod each; and in variables and values with
/// a comma, which set another value of the chart in Python.
#[tokio::test]
async fn helm_is_told_what_the_python_runtime_tells_it() {
    let recorded = crate::testing::python_hosts();
    for case in recorded["kubernetes"]["starts"].as_array().unwrap() {
        let (mut host, _, _) = host(vec![], None);
        host.config.callback_url = "http://127.0.0.1:8000".into();
        host.config.service_account = case["service_account"].as_str().map(str::to_owned);
        host.config.identity_audience = (case["identity"] == true).then(|| "carrier".into());
        host.config.policy.charts.clear();
        let args = Arc::new(Mutex::new(Vec::new()));
        host.helm = Box::new(Recorder(Arc::clone(&args)));
        let agent =
            agent_with("coder", json!({ "helm_chart": case["helm_chart"], "helm_values": case["helm_values"] }));
        let volume = &case["volume"];
        let volume = volume.is_object().then(|| Volume {
            mount_point: volume["pvc_mount_point"].as_str().unwrap().into(),
            name: volume["pvc_name"].as_str().map(str::to_owned),
            ttl: None,
        });
        let env = serde_json::from_value(case["env"].clone()).unwrap();
        // The agent of this release never answers.
        let task = HostTask { place: PLACE, agent: &agent, env, health_timeout: Some(0), volume: volume.as_ref() };
        assert!(host.start(task).await.is_err());

        let release = release_name(PLACE);
        let ours = args.lock().unwrap().clone();
        let theirs: Vec<Vec<String>> = serde_json::from_value(case["helm"].clone()).unwrap();
        let (start, their_start) = (&ours[0], &theirs[0]);
        let fixed =
            |args: &[String]| args.iter().take_while(|arg| !arg.starts_with("--set")).cloned().collect::<Vec<_>>();
        let renamed = |args: Vec<String>| args.join(" ").replace("agent-coder-01234567", &release);
        assert_eq!(fixed(start).join(" "), renamed(fixed(their_start)));
        assert_eq!(ours[1].join(" "), renamed(theirs[1].clone()));

        let (values, mut expected) = (values_of(start), values_of(their_start));
        let name = case["name"].as_str().unwrap();
        if name.starts_with("comma") {
            assert_eq!(expected.remove("serviceAccount.name").as_deref(), Some("admin"));
            let (key, cut) = if name == "comma in a value" { ("image.tag", "v1") } else { ("env.X", "a") };
            assert_eq!(expected.insert(key.into(), format!("{cut},serviceAccount.name=admin")).as_deref(), Some(cut));
        }
        if let Some(debug) = expected.get_mut("debug") {
            // Helm takes both for a boolean.
            *debug = debug.to_lowercase();
        }
        assert_eq!(values, expected, "{name}");
    }
}

struct Recorder(Arc<Mutex<Vec<Vec<String>>>>);

#[async_trait]
impl Helm for Recorder {
    async fn run(&self, args: Vec<String>, _: Option<&str>) -> Result<Output> {
        self.0.lock().unwrap().push(args);
        Ok(Output { ok: true, ..Output::default() })
    }
}

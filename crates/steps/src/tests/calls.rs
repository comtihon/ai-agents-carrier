use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{
    CodingService, CodingTask, McpTools, PublishRequest, Publisher, RunListener, RunStarter, ServiceIdentity, StartRun,
    ToolSpec, TopicPolicy,
};
use carrier_core::step::StepType;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_net::{HttpClient, HttpOptions};
use carrier_store::MemoryStore;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::testing::{build, context, done, effects, failed, ignored, run, step};
use crate::triggers::{CronConfig, HttpAuthMode, HttpTriggerConfig, Misfire, PubsubConfig, CRON, HTTP, PUBSUB};
use crate::{ConversationCleanup, Execute, HttpCall, Mcp, PubsubPublish, Storage, SubWorkflow, TopicPublisher};

struct Identity;

#[async_trait]
impl ServiceIdentity for Identity {
    async fn token(&self, identity: Option<&str>, url: &str) -> Result<String> {
        if url.contains("/foreign") {
            return Err(Error::Forbidden("the service identity token may not be sent there".into()));
        }
        Ok(format!("token-of-{}", identity.unwrap_or("default")))
    }
}

fn http_call() -> HttpCall {
    HttpCall::new(HttpClient::trusted(HttpOptions::default()).unwrap(), Some(Arc::new(Identity)))
}

#[tokio::test]
async fn http_call_sends_what_the_step_says() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/items/7"))
        .and(header("x-n", "3"))
        .and(header("authorization", "Bearer token-of-billing"))
        .and(body_json(json!({"name": "Ann", "tags": [1, 2]})))
        .respond_with(ResponseTemplate::new(201).set_body_string("made"))
        .expect(1)
        .mount(&server)
        .await;
    let fields = json!({
        "url": format!("{}/items/{{id}}", server.uri()), "method": "post", "headers": {"X-N": 3},
        "body": {"name": "{name}", "tags": "{tags}"}, "auth": "service_identity", "auth_identity": "billing",
    });
    let state = json!({"id": 7, "name": "Ann", "tags": [1, 2]});
    assert_eq!(done(&http_call(), fields, state).await, json!({"s": {"status": 201, "body": "made"}}));
}

#[tokio::test]
async fn only_methods_with_a_body_send_one() {
    let server = MockServer::start().await;
    Mock::given(path("/")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
    for (name, sent) in [("GET", false), ("DELETE", false), ("HEAD", false), ("PATCH", true)] {
        done(&http_call(), json!({"url": server.uri(), "method": name, "body": {"a": 1}}), json!({})).await;
        let request = server.received_requests().await.unwrap().pop().unwrap();
        assert_eq!(!request.body.is_empty(), sent, "{name}");
    }
}

#[tokio::test]
async fn an_explicit_authorization_header_wins() {
    let server = MockServer::start().await;
    Mock::given(header("authorization", "Basic mine"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let headers = json!({"authorization": "Basic mine"});
    done(&http_call(), json!({"url": server.uri(), "auth": "service_identity", "headers": headers}), json!({})).await;
}

#[tokio::test]
async fn http_call_failures() {
    let server = MockServer::start().await;
    Mock::given(path("/bad")).respond_with(ResponseTemplate::new(404).set_body_string("nope")).mount(&server).await;
    let bad = format!("{}/bad", server.uri());
    let Err(NodeError::Fatal(error)) = run(&http_call(), json!({"url": bad}), json!({})).await else { panic!() };
    assert!(error.starts_with("HTTP 404 from GET") && error.ends_with("nope"), "{error}");
    let ignored = done(&http_call(), json!({"url": bad, "ignore_http_errors": true}), json!({})).await;
    assert_eq!(ignored["s"]["status"], 404);

    let foreign = json!({"url": format!("{}/foreign", server.uri()), "auth": "service_identity"});
    assert!(matches!(run(&http_call(), foreign, json!({})).await, Err(NodeError::Fatal(_))));
    let nobody = json!({"url": "http://127.0.0.1:1/", "ignore_http_errors": true});
    let (update, error) = failed(&http_call(), nobody, json!({})).await;
    assert_eq!(update, json!({"s": {"error": error}}));
    assert!(build(&http_call(), json!({"url": "x", "auth": "oauth"})).is_err());
    let kind = http_call();
    assert!(kind.admin_only(&step(&kind, json!({}))).unwrap().contains("require admin permission"));

    let guarded = HttpCall::new(HttpClient::new(Default::default()).unwrap(), None);
    let metadata = json!({"url": "http://169.254.169.254/latest"});
    assert!(matches!(run(&guarded, metadata, json!({})).await, Err(NodeError::Fatal(_))));
}

#[tokio::test]
async fn an_http_call_that_ignores_errors_goes_on_after_each() {
    let server = MockServer::start().await;
    Mock::given(path("/bad")).respond_with(ResponseTemplate::new(503)).mount(&server).await;
    for url in [format!("{}/bad", server.uri()), format!("{}/foreign", server.uri()), "http://127.0.0.1:1/".into()] {
        let fields = json!({"url": url, "auth": "service_identity", "ignore_errors": true});
        let (update, error) = ignored(&http_call(), fields, json!({})).await;
        assert_eq!(update, json!({"s": {"error": error}}), "{url}");
    }
    // What is no error for the step is none to ignore.
    let both = json!({"url": format!("{}/bad", server.uri()), "ignore_errors": true, "ignore_http_errors": true});
    assert_eq!(done(&http_call(), both, json!({})).await["s"]["status"], 503);
}

#[tokio::test]
async fn an_unanswered_http_call_is_retried_first() {
    for ignore in [false, true] {
        let fields = json!({"url": "http://127.0.0.1:1/", "ignore_errors": ignore, "retry": {"max_attempts": 2}});
        let node = build(&http_call(), fields).unwrap();
        assert!(matches!(node.run(context(json!({}))).await, Err(NodeError::Transient(_))));
        let last = NodeContext { attempt: 2, ..context(json!({})) };
        let outcome = node.run(last).await.unwrap();
        assert_eq!(matches!(outcome, NodeOutcome::SoftFailed { .. }), ignore, "{outcome:?}");
    }
}

struct Tools;

#[async_trait]
impl McpTools for Tools {
    async fn list(&self) -> Result<Vec<ToolSpec>> {
        Ok(Vec::new())
    }

    async fn call(&self, tool: &str, arguments: Object) -> Result<Value> {
        match tool {
            "echo" => Ok(json!({"content": [{"type": "text", "text": Value::Object(arguments).to_string()}]})),
            "refuse" => Ok(json!({"isError": true, "content": [{"type": "text", "text": "no access"}]})),
            other => Err(Error::not_found("tool", other)),
        }
    }
}

#[tokio::test]
async fn mcp_calls_a_tool() {
    let kind = Mcp::new(Arc::new(Tools));
    let fields = json!({"output_key": "o", "tool": "echo", "tool_input": {"q": "{q}", "n": 2}});
    let update = done(&kind, fields, json!({"q": "x"})).await;
    let echoed: Value = serde_json::from_str(update["o"].as_str().unwrap()).unwrap();
    assert_eq!(echoed, json!({"q": "x", "n": 2}));
    assert_eq!(update["_mcp_output_s"], update["o"]);
    let (update, _) = failed(&kind, json!({"output_key": "o", "tool": "refuse"}), json!({})).await;
    assert_eq!(update, json!({"o": "Error calling 'refuse': no access"}));
    let (update, _) = failed(&kind, json!({"tool": "nope"}), json!({})).await;
    assert_eq!(update, json!({"error": "MCP tool 'nope' not available"}));
}

#[derive(Default)]
struct Topics(Mutex<Vec<PublishRequest>>);

#[async_trait]
impl Publisher for Topics {
    async fn publish(&self, request: PublishRequest) -> Result<String> {
        if request.topic.ends_with("broken") {
            return Err(Error::Upstream("403".into()));
        }
        self.0.lock().unwrap().push(request);
        Ok("m1".into())
    }
}

#[tokio::test]
async fn publishing_is_limited_to_allowed_topics() {
    let topics = Arc::new(Topics::default());
    let kind = |allowed: &[&str]| {
        let allowed_topics = allowed.iter().map(|topic| (*topic).to_owned()).collect();
        let policy = TopicPolicy { project_id: Some("p1".into()), allowed_topics };
        PubsubPublish::new(TopicPublisher::new(Some(Arc::clone(&topics) as _), policy), effects())
    };
    let fields = json!({
        "topic": "events-{kind}", "data": {"id": "{id}", "rows": "{rows}"}, "attributes": {"n": 1, "k": "{kind}"},
    });
    let state = json!({"kind": "a", "id": 5, "rows": [1]});
    let update = done(&kind(&["events-*"]), fields.clone(), state.clone()).await;
    assert_eq!(update["s"], json!({"message_id": "m1", "topic": "projects/p1/topics/events-a"}));
    let sent = topics.0.lock().unwrap().pop().unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&sent.data).unwrap(), json!({"id": "5", "rows": [1]}));
    assert_eq!((sent.attributes["n"].as_str(), sent.attributes["k"].as_str()), ("1", "a"));

    for allowed in [&[][..], &["other"]] {
        failed(&kind(allowed), fields.clone(), state.clone()).await;
    }
    let broken = json!({"topic": "events-broken", "ignore_errors": true});
    assert!(matches!(run(&kind(&["*"]), broken, json!({})).await, Ok(NodeOutcome::SoftFailed { .. })));
    assert!(build(&kind(&["*"]), json!({"topic": ""})).is_err());
    assert!(topics.0.lock().unwrap().is_empty());
}

#[derive(Default)]
struct Starts(Mutex<Vec<StartRun>>);

#[async_trait]
impl RunStarter for Starts {
    async fn start(&self, request: StartRun) -> Result<String> {
        if request.workflow_id == "gone" {
            return Err(Error::not_found("workflow", "gone"));
        }
        self.0.lock().unwrap().push(request);
        Ok("child".into())
    }
}

#[tokio::test]
async fn a_sub_workflow_is_started_once_and_not_waited_for() {
    let starts = Arc::new(Starts::default());
    let kind = SubWorkflow::new(Arc::clone(&starts) as _, effects());
    let node = build(&kind, json!({"workflow_id": "other", "input_template": "do {x}"})).unwrap();
    for recovered in [false, true] {
        let ctx = NodeContext { recovered, ..context(json!({"x": 1})) };
        let NodeOutcome::Done(update) = node.run(ctx).await.unwrap() else { panic!() };
        assert_eq!(
            Value::from(update),
            json!({"s_result": {"child_run_id": "child", "workflow_id": "other", "status": "started"}})
        );
    }
    let started: Vec<_> = starts.0.lock().unwrap().drain(..).collect();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].user_request, "do 1");
    assert!(started[0].trigger_message_id.as_deref().unwrap().starts_with("step:"));
    // A run that is retried counts its visits anew; this is another start.
    node.run(context(json!({"x": 1}))).await.unwrap();
    let again = starts.0.lock().unwrap().pop().unwrap();
    assert_ne!(again.trigger_message_id, started[0].trigger_message_id);
    let kind = SubWorkflow::new(starts, effects());
    let expected = json!({"s_result": {"error": "workflow 'gone' not found"}});
    assert_eq!(failed(&kind, json!({"workflow_id": "gone"}), json!({})).await.0, expected);
    let fields = json!({"workflow_id": "gone", "ignore_errors": true});
    assert_eq!(ignored(&kind, fields, json!({})).await.0, expected);
}

#[derive(Default)]
struct Coder {
    log: Mutex<Vec<String>>,
    broken: bool,
    /// What the next looks find; afterwards the task is done.
    looks: Mutex<Vec<Result<Option<Value>>>>,
}

#[async_trait]
impl CodingService for Coder {
    async fn start(&self, task: &CodingTask) -> Result<String> {
        self.log.lock().unwrap().push(format!("start {} {}", task.repo, task.instructions));
        Ok(task.conversation_id.clone().unwrap_or_else(|| "c1".into()))
    }

    async fn wait(&self, conversation: &str, _: &CodingTask) -> Result<Value> {
        self.log.lock().unwrap().push(format!("wait {conversation}"));
        if self.broken {
            Err(Error::Upstream("agent failed".into()))
        } else {
            Ok(json!({"pr": 1}))
        }
    }

    async fn look(&self, conversation: &str, task: &CodingTask) -> Result<Option<Value>> {
        let next = self.looks.lock().unwrap().pop();
        match next {
            Some(found) => found,
            None => self.wait(conversation, task).await.map(Some),
        }
    }

    async fn close(&self, conversation: &str) -> Result<()> {
        self.log.lock().unwrap().push(format!("close {conversation}"));
        Ok(())
    }
}

#[tokio::test]
async fn a_coding_task_keeps_its_conversation() {
    let coder = Arc::new(Coder::default());
    let kind = Execute::new(Some(Arc::clone(&coder) as _), effects());
    let node = build(&kind, json!({"conversation_id": "main"})).unwrap();
    let state = json!({"repo": "r", "plan": "p"});
    let NodeOutcome::Done(update) = to_the_end(&node, context(state.clone())).await.unwrap() else { panic!() };
    assert_eq!(
        Value::from(update.clone()),
        json!({"s_result": {"pr": 1}, "_openhands_conv_s": "c1", "_conv_map": {"main": "c1"}})
    );
    // After a crash the step waits for the task it already gave out.
    to_the_end(&node, NodeContext { recovered: true, ..context(state) }).await.unwrap();
    assert_eq!(*coder.log.lock().unwrap(), ["start r p", "wait c1", "wait c1"]);

    let run = json!({"id": "run-1", "graph_id": "wf", "status": "completed", "state": update});
    ConversationCleanup::new(Arc::clone(&coder) as _).ended(&serde_json::from_value(run).unwrap()).await.unwrap();
    assert_eq!(coder.log.lock().unwrap().last().unwrap(), "close c1");

    let off = Execute::new(None, effects());
    assert_eq!(done(&off, json!({}), json!({})).await["s_result"], "OpenHands not configured");
    let broken = Execute::new(Some(Arc::new(Coder { broken: true, ..Coder::default() })), effects());
    let node = build(&broken, json!({})).unwrap();
    let NodeOutcome::Failed { update, .. } = to_the_end(&node, context(json!({}))).await.unwrap() else { panic!() };
    assert_eq!(update["s_result"]["error"], "agent failed");
    let strict = to_the_end(&build(&broken, json!({"stop_on_failure": true})).unwrap(), context(json!({}))).await;
    assert_eq!(strict, Err(NodeError::Fatal("agent failed".into())));
}

#[tokio::test]
async fn a_working_conversation_holds_no_task() {
    let blip = || Err(Error::Unavailable("503".into()));
    let node_with = |looks: Vec<Result<Option<Value>>>| {
        let coder = Arc::new(Coder { looks: Mutex::new(looks), ..Coder::default() });
        (build(&Execute::new(Some(Arc::clone(&coder) as _), effects()), json!({})).unwrap(), coder)
    };
    let state = json!({"repo": "r", "plan": "p"});
    let look = |scratch: &Option<Value>| NodeContext { scratch: scratch.clone(), ..context(state.clone()) };
    let asleep = |outcome: crate::outcome::Outcome| {
        let Ok(NodeOutcome::Again { after, scratch, .. }) = outcome else { panic!("{outcome:?}") };
        assert_eq!(after, Duration::from_secs(10));
        Some(scratch)
    };

    let (node, coder) = node_with(vec![blip(), Ok(None)]);
    let first = asleep(node.run(look(&None)).await);
    assert_eq!(*coder.log.lock().unwrap(), ["start r p"]);
    let working = asleep(node.run(look(&first)).await);
    assert_eq!(working, first);
    let second = asleep(node.run(look(&working)).await);
    assert_eq!(second.as_ref().unwrap()["failures"], 1);
    let NodeOutcome::Done(update) = node.run(look(&second)).await.unwrap() else { panic!() };
    assert_eq!((&update["s_result"], &update["_openhands_conv_s"]), (&json!({"pr": 1}), &json!("c1")));
    assert_eq!(*coder.log.lock().unwrap(), ["start r p", "wait c1"], "the task is given out once");

    // It takes too long.
    let (node, _) = node_with(vec![Ok(None)]);
    let mut late = first.clone().unwrap();
    late["until"] = json!("2020-01-01T00:00:00Z");
    let outcome = node.run(look(&Some(late))).await.unwrap();
    let NodeOutcome::Failed { error, .. } = outcome else { panic!("{outcome:?}") };
    assert_eq!(error, "OpenHands conversation c1 did not finish within 3600s");

    // The service stays away.
    let (node, _) = node_with(vec![blip()]);
    let mut lost = first.unwrap();
    lost["failures"] = json!(5);
    assert!(matches!(node.run(look(&Some(lost))).await, Ok(NodeOutcome::Failed { .. })));
}

/// Run a node again and again, as the engine does, without the pauses.
async fn to_the_end(node: &Arc<dyn Node>, mut ctx: NodeContext) -> crate::outcome::Outcome {
    loop {
        match node.run(ctx.clone()).await {
            Ok(NodeOutcome::Again { scratch, .. }) => {
                ctx = NodeContext { scratch: Some(scratch), recovered: false, ..ctx };
            }
            outcome => return outcome,
        }
    }
}

#[tokio::test]
async fn storage_belongs_to_its_workflow() {
    let store = MemoryStore::new();
    let kind = Storage::new(Arc::new(store.workflow_storage()));
    let state = json!({"k": "seen", "v": [1, 2]});
    let set = json!({"action": "set", "key": "{k}", "value": {"ids": "{v}"}, "workflow_id": "other"});
    assert_eq!(done(&kind, set, state.clone()).await["s"], json!({"key": "seen", "saved": true}));
    assert_eq!(done(&kind, json!({"key": "seen"}), state.clone()).await["s"], json!({"ids": [1, 2]}));
    assert_eq!(done(&kind, json!({"key": "never"}), state.clone()).await["s"], Value::Null);
    let other = done(&kind, json!({"action": "keys"}), state.clone()).await;
    assert_eq!(other["s"], json!(["seen"]));
    use carrier_core::ports::KeyValueStore;
    assert!(store.workflow_storage().keys("other").await.unwrap().is_empty());
    done(&kind, json!({"action": "delete", "key": "seen"}), state.clone()).await;
    assert_eq!(done(&kind, json!({"key": "seen"}), state.clone()).await["s"], Value::Null);
    assert!(failed(&kind, json!({"key": " "}), state.clone()).await.1.contains("non-empty 'key'"));
    assert!(build(&kind, json!({"action": "clear"})).is_err());

    let off = crate::testing::workflow(json!({"use_storage": false}));
    let node = kind.build(&step(&kind, json!({"key": "a"})), &carrier_core::step::BuildContext { workflow: &off });
    let outcome = node.unwrap().run(context(state)).await.unwrap();
    assert!(matches!(outcome, NodeOutcome::Failed { error, .. } if error.contains("enable storage")));
}

#[tokio::test]
async fn triggers_pass_their_event_on() {
    let payload = json!({"a": 1});
    let update = done(&HTTP, json!({}), json!({"trigger_payload": payload})).await;
    assert_eq!(update["trigger_payload"], payload);
    assert_eq!(serde_json::from_str::<Value>(update["request"].as_str().unwrap()).unwrap(), payload);
    let asked = done(&HTTP, json!({"output_key": "e"}), json!({"trigger_payload": payload, "request": "r"})).await;
    assert_eq!(asked, json!({"e": payload}));
    assert_eq!(done(&CRON, json!({}), json!({})).await, json!({"trigger_info": {}}));
}

#[test]
fn trigger_settings_are_lenient_about_empty_fields() {
    let cron = |fields| CronConfig::of(&step(&CRON, fields));
    let config = cron(json!({"schedule": "", "timezone": null, "misfire_grace_s": "30", "misfire": "catch_up_once"}));
    let config = config.unwrap();
    assert!(config.timing.is_none());
    assert_eq!((config.misfire, config.max_pending), (Misfire::CatchUpOnce, 1));
    assert_eq!(config.misfire_grace, Some(chrono::TimeDelta::seconds(30)));
    assert_eq!(cron(json!({"max_pending": "0", "misfire_grace_s": 0})).unwrap().max_pending, 0);
    let now = "2026-12-01T10:00:00Z".parse().unwrap();
    assert_eq!(config.request("wf", now), "Scheduled run of wf");
    assert_eq!(
        cron(json!({"request_template": "Report {date} {x}"})).unwrap().request("wf", now),
        "Report 2026-12-01 {x}"
    );
    for bad in [
        json!({"misfire": "always"}),
        json!({"schedule": "often"}),
        json!({"schedule": "61 * * * *"}),
        json!({"every": "0.2s"}),
        json!({"schedule": "0 9 * * *", "every": "5m"}),
    ] {
        assert!(cron(bad.clone()).is_err(), "{bad}");
    }
    assert_eq!(cron(json!({"every": "5m"})).unwrap().timing.unwrap().to_string(), "every 300s");

    let http = HttpTriggerConfig::of(&step(&HTTP, json!({"auth_mode": "Bearer", "signature_header": ""}))).unwrap();
    assert_eq!((http.auth_mode, http.signature_header()), (HttpAuthMode::Bearer, "X-Webhook-Signature"));

    let pubsub = PubsubConfig::of(&step(&PUBSUB, json!({"datasource": "orders", "max_messages": "5"}))).unwrap();
    assert_eq!((pubsub.event(), pubsub.max_messages), (Some("orders"), Some(5)));
    assert!(build(&PUBSUB, json!({})).is_err());
}

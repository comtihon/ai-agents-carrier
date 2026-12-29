use carrier_core::{json, Value};
use carrier_net::test_server::TestServer;

use super::*;
use crate::testing::{agent_with, python_hosts, HttpCall};

/// A daemon with one container, whose port is that of a healthy agent.
async fn daemon() -> TestServer {
    let agent = TestServer::json(json!({})).await;
    let port = agent.url().rsplit(':').next().unwrap().to_owned();
    TestServer::with(move |request| {
        let _ = &agent;
        let call = HttpCall::parse(request);
        match (call.method.as_str(), call.path.as_str()) {
            ("POST", "/containers/create") => (201, json!({ "Id": "c1", "Warnings": [] })),
            ("GET", "/containers/json") => (200, json!([{ "Id": "c1" }])),
            ("GET", "/containers/c1/json") => {
                let ports = json!({ "8000/tcp": [{ "HostIp": "0.0.0.0", "HostPort": port }] });
                let config = json!({ "Env": ["TOKEN=t", "TOKEN_2=u"] });
                (200, json!({ "Id": "c1", "Config": config, "NetworkSettings": { "Ports": ports } }))
            }
            _ => (200, json!({})),
        }
    })
    .await
}

fn host(url: &str) -> DockerHost {
    let http = AgentHttp::new(carrier_net::HttpClient::trusted(Default::default()).unwrap());
    let docker = Docker::connect_with_http(url, 5, bollard::API_DEFAULT_VERSION).unwrap();
    DockerHost { docker, ..DockerHost::new(http, None, "http://127.0.0.1:8000").unwrap() }
}

fn calls(server: &TestServer) -> Vec<HttpCall> {
    server.requests().iter().map(|request| HttpCall::parse(request)).collect()
}

/// The body of a container, in an order of its own.
fn container(calls: &[HttpCall]) -> Value {
    let mut body = calls.iter().find(|call| call.path == "/containers/create").unwrap().body.clone();
    let env = body["Env"].as_array_mut().unwrap();
    env.sort_by_key(ToString::to_string);
    body
}

/// Differs in two things: a container has the label of its task, by which
/// parallel steps of a run tell theirs apart, and it is removed by force with
/// its volumes instead of stopped first, after its agent was asked to end.
#[tokio::test]
async fn docker_is_told_what_the_python_runtime_tells_it() {
    let recorded = python_hosts();
    let run_id = recorded["run_id"].as_str().unwrap();
    for case in recorded["docker"].as_array().unwrap() {
        let server = daemon().await;
        let host = host(&server.url());
        let agent = agent_with("coder", json!({ "image": case["image"] }));
        let place = Place { run_id, task_id: "t", agent_id: "coder", server: None };
        let env = serde_json::from_value(case["env"].clone()).unwrap();
        host.start(HostTask { place, agent: &agent, env, health_timeout: Some(5), volume: None }).await.unwrap();

        let (ours, theirs) = (calls(&server), HttpCall::list(&case["start"]));
        let pull = |calls: &[HttpCall]| {
            let mut query = calls.iter().find(|c| c.path == "/images/create").unwrap().query.clone();
            // The default, spelled out.
            query.retain(|_, value| value != "");
            query
        };
        assert_eq!(pull(&ours), pull(&theirs), "{}", case["name"]);
        let (mut ours, theirs) = (container(&ours), container(&theirs));
        assert_eq!(ours["Labels"].as_object_mut().unwrap().remove(TASK_LABEL), Some(json!("t")));
        assert_eq!(ours, theirs, "{}", case["name"]);

        let before = server.requests().len();
        host.cleanup(run_id).await.unwrap();
        let (ours, theirs) = (calls(&server).split_off(before), HttpCall::list(&case["cleanup"]));
        assert_eq!(ours[0].query["filters"], theirs[0].query["filters"]);
        // Python leaves containers that ended by themselves.
        assert_eq!((&ours[0].query["all"], theirs[0].query.get("all")), (&json!("true"), None));
        let removed = ours.last().unwrap();
        assert_eq!((removed.method.as_str(), removed.path.as_str()), ("DELETE", "/containers/c1"));
        assert_eq!((&removed.query["force"], &removed.query["v"]), (&json!("true"), &json!("true")));
    }
}

#[tokio::test]
async fn a_variable_is_read_by_its_whole_name() {
    let server = daemon().await;
    let place = Place { run_id: "r", task_id: "t", agent_id: "a", server: None };
    let host = host(&server.url());
    assert_eq!(host.variable(place, "TOKEN").await.as_deref(), Some("t"));
    assert_eq!(host.variable(place, "TOK").await, None);
}

#[test]
fn an_image_without_a_version_is_recognised() {
    for (image, named) in [
        ("agent", false),
        ("localhost:5000/agent", false),
        ("agent:v1", true),
        ("localhost:5000/acme/agent:v1", true),
        ("ghcr.io/acme/agent@sha256:aa", true),
    ] {
        assert_eq!(names_version(image), named, "{image}");
    }
}

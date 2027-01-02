//! Whole runs.

use carrier_core::interrupt::Decision;
use carrier_core::model::{Caller, Run, RunStatus, StepStatus};
use carrier_core::{json, Value};
use carrier_steps::approvals::{CaseFilter, CaseStatus, Reviewer};
use carrier_steps::artifacts::Delivery;
use futures::TryStreamExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::database::{on_each_database, Database};
use crate::definitions::shipped;
use crate::world::World;

on_each_database!(
    an_incident_is_triaged_in_parallel_and_escalated_after_approval,
    a_rejected_escalation_takes_its_own_route,
    a_loop_ends_by_its_route_or_by_its_limit,
    records_of_a_source_are_scripted_and_exported,
    a_failed_run_is_cleaned_up_after_and_retried,
    a_transient_failure_is_retried_by_policy,
    a_run_is_repeated_from_a_step,
    a_destructive_call_waits_for_its_case,
);

pub fn status(run: &Run, step: &str) -> StepStatus {
    run.step_statuses[step]
}

/// `examples/workflows/parallel-triage.yaml` with every address on `server`,
/// and a paused run of it.
async fn triage(world: &World, server: &MockServer) -> String {
    let entity = json!({
        "spec": {"owner": "payments"}, "metadata": {"annotations": {"slack.com/channel": "#pay"}},
    });
    Mock::given(method("GET")).respond_with(ResponseTemplate::new(200).set_body_json(entity)).mount(server).await;
    Mock::given(method("POST"))
        .and(path("/chat"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true, "ts": "1.0", "channel": "C1"})))
        .mount(server)
        .await;
    let mut definition = json!(shipped("examples/workflows/parallel-triage.yaml"));
    for step in definition["steps"].as_array_mut().unwrap() {
        if step["id"] == "owner_lookup" {
            step["url"] = format!("{}/catalog/{{incident.service}}", server.uri()).into();
        }
        if step["id"] == "confirm_escalation" {
            step["notify"]["url"] = format!("{}/chat", server.uri()).into();
            // The bot token is refused to any host but Slack's.
            step["notify"]["auth"] = Value::Null;
        }
    }
    world.save(json!(shipped("examples/workflows/incident-war-room.yaml"))).await;
    world.save(definition).await;

    let outside = world.outside();
    outside
        .answers
        .lock()
        .unwrap()
        .extend([("You rate production incidents", "High."), ("war room", "Check the logs")]);
    outside.script("extract", |state, _| {
        let incident = &state["incident"];
        json!({"title": incident["title"], "service": incident["service"], "url": "u", "started_at": "now"})
    });
    outside.script("assemble", |state, _| {
        let answer: Value = serde_json::from_str(state["owner_response"]["body"].as_str().unwrap()).unwrap();
        let word = state["severity_raw"].as_str().unwrap().to_lowercase();
        let owner = json!({"team": answer["spec"]["owner"], "slack": "#pay"});
        let mut triage = state["fields"].clone();
        triage["severity"] = word.trim_end_matches('.').into();
        triage["owner"] = owner;
        triage
    });
    let incident = json!({"title": "Checkout down", "service": "checkout", "description": "500s"});
    let id = world.start("parallel-triage", json!({"trigger_payload": incident})).await;
    let run = world.settled(&id).await;
    assert_eq!(run.status, RunStatus::WaitingApproval, "{:?}", run.state.get("error"));
    let requests = server.received_requests().await.unwrap();
    let paths: Vec<&str> = requests.iter().map(|r| r.url.path()).collect();
    assert_eq!(paths, ["/catalog/checkout", "/chat"], "{:?}", run.state);
    let notice = requests.iter().find(|r| r.url.path() == "/chat").unwrap();
    let notice: Value = notice.body_json().unwrap();
    let text = notice["text"].as_str().unwrap();
    assert!(text.contains("Checkout down (checkout), owner payments") && text.contains(&id), "{text}");
    id
}

async fn an_incident_is_triaged_in_parallel_and_escalated_after_approval(database: Database) {
    let (world, server) = (World::new(database).await, MockServer::start().await);
    let id = triage(&world, &server).await;
    let by = Decision { approver_name: Some("Ann".into()), ..Decision::default() };
    world.runs.approve(&Caller::System, &id, by).await.unwrap();
    let run = world.settled(&id).await;
    assert_eq!(run.status, RunStatus::Completed);
    assert!(run.step_statuses.values().all(|s| *s == StepStatus::Finished), "{:?}", run.step_statuses);
    assert_eq!(run.state["approval_history"][0]["approver_name"], "Ann");
    assert_eq!(world.outside().times("assemble"), 1, "the join waits for all three branches");

    let child = world.get(run.state["war_room"]["child_run_id"].as_str().unwrap()).await;
    // On its own from the start: ending the parent does not end it.
    assert_eq!((child.status, child.parent_run_id.as_deref()), (RunStatus::Completed, None));
    assert!(child.user_request.contains("high incident: Checkout down"), "{}", child.user_request);
    assert_eq!(world.outside().posted_to("C0WARROOM"), [":rotating_light: *War room open*\nCheck the logs"]);
    let summary = world.outside().posted_to("C0INCIDENTS").concat();
    assert!(summary.contains("*high* - Checkout down (checkout)") && summary.contains(&child.id), "{summary}");
}

async fn a_rejected_escalation_takes_its_own_route(database: Database) {
    let (world, server) = (World::new(database).await, MockServer::start().await);
    let id = triage(&world, &server).await;
    let decision = Decision { reason: Some("a drill".into()), ..Decision::default() };
    world.runs.reject(&Caller::System, &id, decision).await.unwrap();
    let run = world.settled(&id).await;
    assert_eq!((run.status, &run.state["reject_reason"]), (RunStatus::Rejected, &json!("a drill")));
    assert_eq!((status(&run, "war_room"), status(&run, "summary")), (StepStatus::Pending, StepStatus::Finished));
    assert!(world.outside().posted_to("C0WARROOM").is_empty());
    assert_eq!(world.outside().posted_to("C0INCIDENTS").len(), 1);
}

async fn a_loop_ends_by_its_route_or_by_its_limit(database: Database) {
    let world = World::new(database).await;
    world.outside().script("draft", |state, _| json!(state.get("n").and_then(Value::as_u64).unwrap_or_default() + 1));
    let steps = |enough: u64| {
        json!([
            {"id": "draft", "type": "python", "code": "output = 1", "output_key": "n", "max_loops": 3},
            {"id": "enough", "type": "switch", "routes": [
                {"when": format!("n >= {enough}"), "next": "END"}, {"next": "draft"}]},
        ])
    };
    let run = world.run(steps(3)).await;
    assert_eq!((run.status, &run.state["n"], world.outside().times("draft")), (RunStatus::Completed, &json!(3), 3));

    let run = world.run(steps(4)).await;
    let error = run.state["error"].as_str().unwrap();
    assert_eq!((run.status, error), (RunStatus::Failed, "step 'draft' exceeded max_loops=3"));
    assert_eq!(world.outside().times("draft"), 6);
}

async fn records_of_a_source_are_scripted_and_exported(database: Database) {
    let world = World::new(database).await;
    *world.outside().rows.lock().unwrap() = (0..500).map(|n| json!({"n": n, "text": "x".repeat(50)})).collect();
    world.outside().script("sum", |_, records| {
        json!({"count": records.len(), "sum": records.iter().filter_map(|r| r["n"].as_u64()).sum::<u64>()})
    });
    let steps = json!([
        {"id": "rows", "type": "data_source", "source": "crm", "operation": "list"},
        {"id": "sum", "type": "python", "code": "output = …", "stream": "rows"},
        {"id": "export", "type": "data", "selections": [
            {"name": "rows", "from": "state.rows", "format": "jsonl"},
            {"name": "sum", "from": "state.sum", "format": "json"}]},
    ]);
    let run = world.run(steps).await;
    assert_eq!((run.status, &run.state["sum"]), (RunStatus::Completed, &json!({"count": 500, "sum": 124_750})));
    let artifacts = world.artifacts.list(&run, false).await.unwrap();
    let mut names: Vec<&str> = artifacts.iter().map(|a| a.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["rows", "sum"]);
    let rows = artifacts.iter().find(|a| a.name == "rows").unwrap();
    let Delivery::Stream(file) = world.artifacts.deliver(rows).await.unwrap() else { panic!("redirected") };
    let content = String::from_utf8(file.body.try_concat().await.unwrap()).unwrap();
    assert_eq!(content.lines().count(), 500);
}

fn results(run: &Run) -> &Value {
    &run.state["_on_finish"]["steps"]
}

async fn a_failed_run_is_cleaned_up_after_and_retried(database: Database) {
    let (world, server) = (World::new(database).await, MockServer::start().await);
    let answer = |status| ResponseTemplate::new(status).set_body_string("body");
    Mock::given(path("/work")).respond_with(answer(500)).up_to_n_times(1).with_priority(1).mount(&server).await;
    Mock::given(path("/work")).respond_with(answer(200)).mount(&server).await;
    world.outside().script("first", |_, _| json!("kept"));
    world.outside().script("tidy", |state, _| json!([state["run_status"], state["failed_step"]]));
    let definition = json!({
        "steps": [
            {"id": "first", "type": "python", "code": "output = 1"},
            {"id": "work", "type": "http_call", "url": format!("{}/work", server.uri())},
        ],
        "on_finish": [
            {"id": "tidy", "type": "python", "code": "output = 1"},
            {"id": "tell", "type": "slack", "action": "post", "channel": "C1", "when": "run_status == 'failed'",
             "text": "{workflow_id} {run_status} at {failed_step}"},
        ],
    });
    let id = world.begin(definition, json!({})).await;
    let failed = world.settled(&id).await;
    assert_eq!((failed.status, status(&failed, "work")), (RunStatus::Failed, StepStatus::Failed));
    assert!(failed.state["error"].as_str().unwrap().contains("500"), "{:?}", failed.state["error"]);
    assert_eq!(results(&failed), &json!({"tidy": {"status": "finished"}, "tell": {"status": "finished"}}));
    assert_eq!(world.outside().posted_to("C1"), ["wf failed at work"]);

    world.runs.retry(&Caller::System, &id).await.unwrap();
    let run = world.settled(&id).await;
    assert_eq!((run.status, &run.state["work"]["status"]), (RunStatus::Completed, &json!(200)));
    assert!(run.state.get("error").is_none_or(Value::is_null));
    assert_eq!(world.outside().times("first"), 1, "finished steps are kept");
    assert_eq!(world.outside().posted_to("C1").len(), 1);
}

async fn a_transient_failure_is_retried_by_policy(database: Database) {
    let world = World::new(database).await;
    world.outside().answers.lock().unwrap().push(("hello", "hi"));
    let overloaded = json!({"error": "overloaded"});
    for (outages, left, ignore, status, answer) in [
        (2, 0, false, RunStatus::Completed, &json!("hi")),
        (4, 1, false, RunStatus::Failed, &overloaded),
        (4, 1, true, RunStatus::Completed, &overloaded),
    ] {
        *world.outside().outages.lock().unwrap() = outages;
        let steps = json!([
            {"id": "ask", "type": "llm", "user_template": "hello", "ignore_errors": ignore,
             "retry": {"max_attempts": 3, "initial_seconds": 0}},
        ]);
        let run = world.run(steps).await;
        assert_eq!((run.status, &run.state["ask"]), (status, answer), "{outages} outages, {ignore}");
        assert_eq!(*world.outside().outages.lock().unwrap(), left);
    }
}

async fn a_run_is_repeated_from_a_step(database: Database) {
    let world = World::new(database).await;
    let (a, b) = ("a".repeat(400), "b".repeat(400));
    world.outside().script("one", move |_, _| json!(a));
    world.outside().script("two", |state, _| json!(state["one"].as_str().unwrap().len()));
    world.outside().script("three", |state, _| json!([state["two"], state.get("late")]));
    let steps = json!([
        {"id": "one", "type": "python", "code": "output = 1"},
        {"id": "two", "type": "python", "code": "output = 1"},
        {"id": "three", "type": "python", "code": "output = 1"},
        {"id": "late", "type": "python", "code": "output = 1"},
    ]);
    world.outside().script("late", move |_, _| json!(b));
    let run = world.run(steps).await;
    assert_eq!((run.status, &run.state["three"]), (RunStatus::Completed, &json!([400, null])));

    world.outside().script("two", |state, _| json!(state["one"].as_str().unwrap().len() + 1));
    world.runs.restart_from(&Caller::System, &run.id, "two").await.unwrap();
    let again = world.settled(&run.id).await;
    assert_eq!((again.status, &again.state["three"]), (RunStatus::Completed, &json!([401, null])));
    assert_eq!(world.outside().ran(), ["one", "two", "three", "late", "two", "three", "late"]);
}

async fn a_destructive_call_waits_for_its_case(database: Database) {
    let world = World::new(database).await;
    let steps = json!([
        {"id": "wipe", "type": "data_source", "source": "crm", "operation": "delete"},
        {"id": "after", "type": "python", "code": "output = 1"},
    ]);
    world.outside().script("after", |_, _| json!(1));
    for approved in [false, true] {
        *world.outside().rows.lock().unwrap() = vec![json!({"n": 1}), json!({"n": 2})];
        world.outside().calls.lock().unwrap().clear();
        let run = world.run(steps.clone()).await;
        assert_eq!(run.status, RunStatus::WaitingApproval, "{:?}", run.state);
        assert!(world.outside().calls.lock().unwrap().is_empty());

        let filter = CaseFilter { run_id: Some(run.id.clone()), ..CaseFilter::default() };
        let (cases, _) = world.approvals.list(&filter, 10, 0).await.unwrap();
        assert_eq!((cases.len(), cases[0].affected_rows, cases[0].status), (1, 2, CaseStatus::Pending));
        let by = Reviewer { name: "Ann".into(), ..Reviewer::default() };
        world.desk.answer(&cases[0].id, approved, by, "checked").await.unwrap();
        world.settled(&run.id).await;
        let case = world.approvals.get(&cases[0].id).await.unwrap().unwrap();
        let expected = if approved { CaseStatus::Approved } else { CaseStatus::Rejected };
        assert_eq!((case.status, case.decided_by_name.as_str()), (expected, "Ann"));
        assert_eq!(world.outside().rows.lock().unwrap().is_empty(), approved);
    }
}

use std::collections::BTreeMap;
use std::sync::Mutex;

use carrier_core::model::{Run, RunStatus, StepStatus};
use carrier_core::{json, Value};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

use crate::support::World;

fn counts(expected: &[(&str, usize)]) -> BTreeMap<String, usize> {
    expected.iter().map(|(step, n)| ((*step).to_owned(), *n)).collect()
}

fn state_error(run: &carrier_core::model::Run) -> &str {
    run.state["error"].as_str().unwrap()
}

#[tokio::test]
async fn steps_without_edges_run_in_order() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "a", "type": "work", "set": {"x": 1}},
            {"id": "b", "type": "work", "set": {"y": 2}},
            {"id": "c", "type": "work"},
        ]))
        .await;
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(run.current_step, None);
    assert_eq!(world.script.visits(), counts(&[("a", 1), ("b", 1), ("c", 1)]));
    assert_eq!((&run.state["request"], &run.state["x"], &run.state["y"]), (&json!("go"), &json!(1), &json!(2)));
    assert_eq!(run.step_outputs["a"], json!({"x": 1}));
    assert!(run.step_statuses.values().all(|s| *s == StepStatus::Finished));
    let log: Vec<(&str, &str, &str)> = run
        .routing_log
        .iter()
        .map(|e| (e["event"].as_str().unwrap(), e["node"].as_str().unwrap(), e["target"].as_str().unwrap()))
        .collect();
    assert_eq!(log, [("node_start", "a", ""), ("node_start", "b", ""), ("node_start", "c", "")]);
    assert_eq!(run.routing_log[0]["iteration"], 1);
}

#[tokio::test]
async fn an_explicit_end_stops_a_step_in_the_middle_of_the_array() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "start", "type": "work", "set": {"left": true}, "next": "gate"},
            {"id": "gate", "type": "switch", "routes": [{"when": "left", "next": "branch_a"}, {"next": "branch_b"}]},
            {"id": "done", "type": "work", "next": "END"},
            {"id": "branch_a", "type": "work", "next": "tail"},
            {"id": "branch_b", "type": "work", "next": "done"},
            {"id": "tail", "type": "work", "next": "done"},
        ]))
        .await;
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(world.script.visits(), counts(&[("start", 1), ("branch_a", 1), ("tail", 1), ("done", 1)]));
    assert_eq!(run.step_statuses["branch_b"], StepStatus::Pending);
    let route = run.routing_log.iter().find(|e| e["event"] == "route").unwrap();
    assert_eq!(
        (&route["node"], &route["target"], &route["condition"]),
        (&json!("gate"), &json!("branch_a"), &json!("left"))
    );
}

#[tokio::test]
async fn a_loop_ends_when_its_condition_holds_or_at_max_loops() {
    let review = |max: Value| {
        json!([
            {"id": "execute", "type": "work", "count": "tries", "max_loops": max},
            {"id": "review", "type": "switch", "routes": [{"when": "tries >= 3", "next": "END"}, {"next": "execute"}]},
        ])
    };
    let world = World::new();
    let run = world.run(review(json!(5))).await;
    assert_eq!((run.status, &run.state["tries"]), (RunStatus::Completed, &json!(3)));
    assert_eq!(world.script.count("execute"), 3);

    let world = World::new();
    let run = world.run(review(json!(2))).await;
    assert_eq!(run.status, RunStatus::Failed);
    assert_eq!(state_error(&run), "step 'execute' exceeded max_loops=2");
    assert_eq!(run.step_statuses["execute"], StepStatus::Failed);
}

#[tokio::test]
async fn no_matching_route_fails_the_run_at_the_router() {
    let world = World::new();
    let run = world.run(json!([{"id": "gate", "type": "switch", "routes": [{"when": "absent", "next": "END"}]}])).await;
    assert_eq!(run.status, RunStatus::Failed);
    assert_eq!(
        state_error(&run),
        "router: no route matched on state and no default (when=null) was declared; checked=[\"absent\"]. \
         Add a `when: null` route or a condition that covers this case."
    );
    assert_eq!(run.step_statuses["gate"], StepStatus::Failed);
}

#[tokio::test]
async fn a_step_whose_guard_is_falsy_is_skipped() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "a", "type": "work", "set": {"no": 0, "yes": "x"}},
            {"id": "b", "type": "work", "when": "no"},
            {"id": "c", "type": "work", "when": "missing"},
            {"id": "d", "type": "work", "when": "yes"},
        ]))
        .await;
    assert_eq!(world.script.visits(), counts(&[("a", 1), ("d", 1)]));
    let status = |id: &str| run.step_statuses[id];
    assert_eq!(
        [status("b"), status("c"), status("d")],
        [StepStatus::Skipped, StepStatus::Skipped, StepStatus::Finished]
    );
}

#[tokio::test]
async fn branches_join_once_and_a_failed_one_decides_by_policy() {
    let fan = |policy: &str, failing: Value| {
        json!([
            {"id": "fan", "type": "parallel", "targets": ["a", "b1"]},
            {"id": "a", "type": "work", "set": {"a": 1}, "next": "in"},
            {"id": "b1", "type": "work", "next": "b2"},
            {"id": "b2", "type": "work", "set": {"b": 2}, "fail": failing, "next": "in"},
            {"id": "in", "type": "join", "failure_policy": policy, "next": "tail"},
            {"id": "tail", "type": "work"},
        ])
    };
    let world = World::new();
    let run = world.run(fan("and", Value::Null)).await;
    assert_eq!((run.status, world.script.count("tail")), (RunStatus::Completed, 1));
    assert_eq!((&run.state["a"], &run.state["b"]), (&json!(1), &json!(2)));

    let world = World::new();
    let run = world.run(fan("and", json!("boom"))).await;
    assert_eq!((run.status, state_error(&run), world.script.count("tail")), (RunStatus::Failed, "boom", 0));
}

#[tokio::test]
async fn proceed_or_runs_the_tail_once() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "fan", "type": "parallel", "targets": ["short", "long1"]},
            {"id": "short", "type": "work", "next": "first"},
            {"id": "long1", "type": "work", "next": "long2"},
            {"id": "long2", "type": "work", "next": "first"},
            {"id": "first", "type": "proceed_or", "next": "tail"},
            {"id": "tail", "type": "work"},
        ]))
        .await;
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(world.script.count("tail"), 1);
}

#[tokio::test]
async fn a_recorded_failure_shows_and_the_run_goes_on() {
    let world = World::new();
    let run =
        world.run(json!([{"id": "a", "type": "work", "soft_fail": "no luck", "set": {"partial": 1}}, {"id": "b", "type": "work"}])).await;
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(json!(run.outcome()), "completed_with_errors");
    assert_eq!(run.step_statuses["a"], StepStatus::Failed);
    assert_eq!(run.step_outputs["a"], json!({"partial": 1, "__step_error__": {"step": "a", "error": "no luck"}}));
}

#[tokio::test]
async fn an_ignored_failure_of_the_last_step_does_not_fail_the_run() {
    let world = World::new();
    let run =
        world.run(json!([{"id": "a", "type": "work"}, {"id": "b", "type": "work", "soft_fail": "no luck"}])).await;
    assert_eq!((run.status, run.step_statuses["b"]), (RunStatus::Completed, StepStatus::Failed));
    assert_eq!((json!(run.outcome()), run.state.get("error")), (json!("completed_with_errors"), None));
}

/// The steps after the fan-in run all the same.
#[tokio::test]
async fn a_failure_a_fan_in_lets_pass_fails_the_run_at_its_end() {
    let join = json!({"id": "in", "type": "join", "failure_policy": "or", "next": "tail"});
    let first = json!({"id": "in", "type": "proceed_or", "next": "tail"});
    for fan_in in [join, first] {
        let world = World::new();
        let run = world
            .run(json!([
                {"id": "fan", "type": "parallel", "targets": ["good", "soft", "slow"]},
                {"id": "good", "type": "work", "next": "in"},
                {"id": "soft", "type": "work", "soft_fail": "never mind", "next": "in"},
                {"id": "slow", "type": "work", "next": "bad"},
                {"id": "bad", "type": "work", "record_fail": "boom", "next": "in"},
                fan_in,
                {"id": "tail", "type": "work"},
            ]))
            .await;
        assert_eq!((run.status, state_error(&run)), (RunStatus::Failed, "step 'bad' failed: boom"));
        assert_eq!((json!(run.outcome()), run.current_step.as_deref()), (json!("failed"), Some("bad")));
        assert_eq!((world.script.count("tail"), run.step_statuses["tail"]), (1, StepStatus::Finished));
        // Everybody who hears of the end hears of the failure.
        assert_eq!(*world.listener.ended.lock().unwrap(), [(run.id, RunStatus::Failed)]);
    }
}

/// The last one to arrive takes the run on, failed or not.
#[tokio::test]
async fn a_fan_in_that_lets_failures_pass_goes_on_when_every_branch_failed() {
    for targets in [json!(["a", "b"]), json!(["a"])] {
        let world = World::new();
        let run = world
            .run(json!([
                {"id": "fan", "type": "parallel", "targets": targets},
                {"id": "a", "type": "work", "record_fail": "boom", "next": "in"},
                {"id": "b", "type": "work", "record_fail": "boom", "next": "in"},
                {"id": "in", "type": "join", "failure_policy": "or", "next": "tail"},
                {"id": "tail", "type": "work"},
            ]))
            .await;
        assert_eq!((run.status, world.script.count("tail")), (RunStatus::Failed, 1), "{targets}");
    }
}

#[tokio::test]
async fn a_step_that_works_after_all_has_not_failed() {
    let world = World::new();
    let steps = json!([
        {"id": "fan", "type": "parallel", "targets": ["ok", "a"]},
        {"id": "ok", "type": "work", "next": "in"},
        {"id": "a", "type": "work", "count": "n", "record_fail": "boom", "fail_visits": 2, "next": "in"},
        {"id": "in", "type": "join", "failure_policy": "or", "next": "gate"},
        {"id": "gate", "type": "switch", "routes": [{"when": "n < 3", "next": "fan"}, {"next": "END"}]},
    ]);
    let run = world.run(steps).await;
    assert_eq!((json!(run.outcome()), world.script.count("a")), (json!("succeeded"), 3));
}

#[tokio::test]
async fn a_delayed_route_is_shown_while_it_waits() {
    let world = World::new();
    let steps = json!([
        {"id": "a", "type": "work", "routes": [{"next": "b", "wait_seconds": "0.2"}]},
        {"id": "b", "type": "work"},
    ]);
    let id = world.start(steps).await;
    crate::support::eventually("the delay shows", || async { world.get(&id).await.waiting_transition.is_some() }).await;
    let waiting = world.get(&id).await.waiting_transition.unwrap();
    assert_eq!((waiting.source.as_str(), waiting.target.as_str()), ("a", "b"));
    let run = world.settled(&id).await;
    assert_eq!((run.status, run.waiting_transition), (RunStatus::Completed, None));

    // Neither a number nor positive: no delay.
    for wait in [json!("soon"), json!(-5), json!(0), Value::Null] {
        let world = World::new();
        let run = world
            .run(json!([{"id": "a", "type": "work", "routes": [{"next": "b", "wait_seconds": wait}]},
                                   {"id": "b", "type": "work"}]))
            .await;
        assert_eq!(run.status, RunStatus::Completed);
    }
}

#[tokio::test]
async fn a_route_waits_an_hour_at_most() {
    let world = World::new();
    let steps = json!([
        {"id": "a", "type": "work", "routes": [{"next": "b", "wait_seconds": 99_999}]},
        {"id": "b", "type": "work"},
    ]);
    let id = world.start(steps).await;
    crate::support::eventually("the delay shows", || async { world.get(&id).await.waiting_transition.is_some() }).await;
    let waits = world.get(&id).await.waiting_transition.unwrap().wait_seconds;
    assert!((3590.0..=3600.0).contains(&waits), "{waits}");
    world.runs.shutdown(std::time::Duration::from_secs(1)).await;
}

#[tokio::test]
async fn a_step_can_cancel_the_run() {
    let world = World::new();
    let run =
        world.run(json!([{"id": "a", "type": "work", "cancel_run": "PR closed"}, {"id": "b", "type": "work"}])).await;
    assert_eq!((run.status, state_error(&run)), (RunStatus::Cancelled, "PR closed"));
    assert_eq!(run.state["_pr_closed_cancel"], true);
}

#[tokio::test]
async fn token_counts_add_up_over_a_loop() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "a", "type": "work", "count": "n",
             "set": {"_agent_token_usage_a": {"input": 10, "cost": 0.5, "model": "m"}, "_slack_ts": null}},
            {"id": "again", "type": "switch", "routes": [{"when": "n >= 2", "next": "END"}, {"next": "a"}]},
        ]))
        .await;
    assert_eq!(run.state["_agent_token_usage_a"], json!({"input": 20, "cost": 1.0, "model": "m"}));
}

#[tokio::test]
async fn parallel_branches_meeting_at_a_plain_step_run_it_once() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "fan", "type": "parallel", "targets": ["short", "long1"]},
            {"id": "short", "type": "work", "set": {"s": 1}, "next": "meet"},
            {"id": "long1", "type": "work", "next": "long2"},
            {"id": "long2", "type": "work", "set": {"l": 1}, "next": "meet"},
            {"id": "meet", "type": "work", "next": "tail"},
            {"id": "tail", "type": "work"},
        ]))
        .await;
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!((world.script.count("meet"), world.script.count("tail")), (1, 1));
    let seen = world.script.seen("meet");
    assert!(seen.contains_key("s") && seen.contains_key("l"));
}

#[tokio::test]
async fn a_loop_inside_a_parallel_branch_goes_round_without_the_other() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "fan", "type": "parallel", "targets": ["try", "other"]},
            {"id": "try", "type": "work", "count": "n", "next": "gate"},
            {"id": "gate", "type": "switch", "routes": [{"when": "n >= 3", "next": "meet"}, {"next": "try"}]},
            {"id": "other", "type": "work", "next": "meet"},
            {"id": "meet", "type": "work"},
        ]))
        .await;
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(world.script.visits(), counts(&[("try", 3), ("other", 1), ("meet", 1)]));
}

#[tokio::test]
async fn alternative_routes_meet_without_waiting() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "gate", "type": "switch", "routes": [{"when": "request == 'go'", "next": "a"}, {"next": "b"}]},
            {"id": "a", "type": "work", "next": "meet"},
            {"id": "b", "type": "work", "next": "meet"},
            {"id": "meet", "type": "work"},
        ]))
        .await;
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(world.script.visits(), counts(&[("a", 1), ("meet", 1)]));
}

#[tokio::test]
async fn a_step_skipped_by_its_guard_does_not_use_up_its_loops() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "count", "type": "work", "count": "n", "max_loops": 5},
            {"id": "rare", "type": "work", "when": "never", "max_loops": 1},
            {"id": "once", "type": "work", "when": "last", "max_loops": 1},
            {"id": "mark", "type": "switch", "routes": [
                {"when": "last", "next": "END"}, {"when": "n >= 4", "next": "set"}, {"next": "count"}]},
            {"id": "set", "type": "work", "set": {"last": true}, "next": "count"},
        ]))
        .await;
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.state["error"]);
    assert_eq!(world.script.visits(), counts(&[("count", 5), ("once", 1), ("set", 1)]));
}

/// What every test of this program logged as an error. One for all of them, as
/// in the server: a subscriber per thread misses what others registered.
static ERRORS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Errors;

impl<S: tracing::Subscriber> Layer<S> for Errors {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0 += &format!("{field}={value:?};");
            }
        }
        if *event.metadata().level() == tracing::Level::ERROR {
            let mut text = Text(String::new());
            event.record(&mut text);
            ERRORS.lock().unwrap().push(text.0);
        }
    }
}

#[tokio::test]
async fn a_failed_run_is_logged_as_an_error_once() {
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(Errors)).unwrap();
    let world = World::new();
    let logged = |run: &Run| -> Vec<String> {
        ERRORS.lock().unwrap().iter().filter(|line| line.contains(&run.id)).cloned().collect()
    };
    let run = world.run(json!([{"id": "a", "type": "work"}])).await;
    assert_eq!((run.status, logged(&run)), (RunStatus::Completed, Vec::new()));

    let run = world.run(json!([{"id": "a", "type": "work", "fail": "boom"}])).await;
    let logged = logged(&run);
    assert_eq!((run.status, logged.len()), (RunStatus::Failed, 1), "{logged:?}");
    for part in [&format!("message=workflow '{}', step 'a' failed;", run.graph_id), "boom"] {
        assert!(logged[0].contains(part), "{part}: {logged:?}");
    }
}

use carrier_core::model::{Run, RunStatus, RunnerWorkspace};
use carrier_core::ports::RunStore;
use chrono::Utc;

use super::*;

async fn add_run(world: &World, id: &str, status: RunStatus, places: &[(&str, &str)]) {
    let mut run = Run::new(id, "w", "");
    run.status = status;
    for (runner_id, dir) in places {
        run.runner_workspaces.push(RunnerWorkspace {
            step_id: "s".into(),
            runner_id: (*runner_id).into(),
            dir: (*dir).into(),
            recorded_at: Utc::now() - chrono::TimeDelta::days(30),
        });
    }
    world.store.runs().create(&run).await.unwrap();
}

/// What carrier says within `wait`, to a machine that shows it is alive.
async fn within(machine: &mut BoxSocket, wait: Duration) -> Option<Value> {
    let talk = async {
        loop {
            tokio::select! {
                message = next_of_all(machine) => return message,
                () = tokio::time::sleep(Duration::from_secs(30)) => {}
            }
            say(machine, json!({"method": "_proxy/ping"})).await;
        }
    };
    tokio::time::timeout(wait, talk).await.ok()
}

/// The next list, answered with `answer`.
async fn kept(machine: &mut BoxSocket, answer: Value) -> Value {
    let ask = within(machine, Duration::from_secs(3700)).await.expect("a list every hour");
    assert_eq!(ask["method"], "_proxy/keep_workspaces", "{ask}");
    let mut reply = json!({ "id": ask["id"] });
    reply.as_object_mut().unwrap().extend(answer.as_object().unwrap().clone());
    say(machine, reply).await;
    ask["params"]["dirs"].clone()
}

#[tokio::test(start_paused = true)]
async fn a_machine_hears_which_directories_unfinished_runs_need() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    for (id, status) in [
        ("approval", RunStatus::WaitingApproval),
        ("agent", RunStatus::WaitingAgent),
        ("quota", RunStatus::WaitingQuota),
        ("running", RunStatus::Running),
        ("completed", RunStatus::Completed),
        ("failed", RunStatus::Failed),
        ("cancelled", RunStatus::Cancelled),
        ("rejected", RunStatus::Rejected),
    ] {
        add_run(&world, id, status, &[("r", &format!("/w/{id}")), ("other", &format!("/o/{id}"))]).await;
    }
    // A job of a dynamic step, and a run from a version that used the state.
    let mut job = Run::new("job", "w", "");
    job.parent_run_id = Some("running".into());
    job.status = RunStatus::WaitingApproval;
    job.state.insert("_runner_workspace_s".into(), json!({"runner_id": "r", "dir": "/w/job"}));
    world.store.runs().create(&job).await.unwrap();

    let mut machine = connect(&world, &runner, json!({})).await;
    let first = kept(&mut machine, json!({"result": {"kept": 5}})).await;
    assert_eq!(first, json!(["/w/agent", "/w/approval", "/w/job", "/w/quota", "/w/running"]));

    // An hour later one of them is over; a refused list does not end it.
    let over = world.store.runs().transition("approval", &[RunStatus::WaitingApproval], RunStatus::Completed).await;
    assert!(over.unwrap().is_some());
    let second = kept(&mut machine, json!({"error": {"code": -32000, "message": "disk error"}})).await;
    assert_eq!(second, json!(["/w/agent", "/w/job", "/w/quota", "/w/running"]));
    assert_eq!(kept(&mut machine, json!({"result": {"kept": 4}})).await, second);
}

#[tokio::test(start_paused = true)]
async fn a_machine_without_such_runs_gets_an_empty_list() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    let mut machine = connect(&world, &runner, json!({})).await;
    assert_eq!(kept(&mut machine, json!({"result": {"kept": 0}})).await, json!([]));
}

#[tokio::test(start_paused = true)]
async fn an_older_proxy_is_told_once() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    let mut machine = connect(&world, &runner, json!({})).await;
    let unknown = json!({"error": {"code": -32601, "message": "unknown method _proxy/keep_workspaces"}});
    kept(&mut machine, unknown).await;
    assert_eq!(within(&mut machine, Duration::from_secs(3 * 3600)).await, None);
}

#[tokio::test(start_paused = true)]
async fn the_lists_end_with_the_connection() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    let mut machine = connect(&world, &runner, json!({})).await;
    kept(&mut machine, json!({"result": {"kept": 0}})).await;
    let session = Arc::downgrade(&world.hub.session("r").unwrap());
    drop(machine);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(session.upgrade().is_none(), "something still holds the ended session");
}

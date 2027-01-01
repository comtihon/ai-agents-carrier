//! A person is asked because the base branch or a runner is broken, and then it
//! works again: `packs/github/fix-pull-requests.yaml` behind the shipped rule.

use carrier_core::interrupt::Decision;

use super::*;

const LABEL: &str = "DELETE /repos/acme/api/issues/7/labels/carrier%2Dneeds%2Dhuman";

/// A pull request that only a person can help, as far as carrier knows.
async fn asking(block: impl FnOnce(&World)) -> Flow {
    let flow = Flow::new().await;
    block(&flow.world);
    flow.checked(7, "abc123").await;
    assert_eq!(flow.ended().await, [RunStatus::WaitingApproval], "{:?}", flow.world.comments().await);
    assert_eq!(flow.world.labels_of(7).await, ["carrier-fixing", "carrier-needs-human"]);
    flow.world.assert_visited();
    let labels = json!({"labels": [{"name": "carrier-needs-human"}]});
    flow.world.hub.pulls(&[with(update(7, "abc123"), labels)]);
    assert_eq!(flow.reconcile().await, (json!(0), json!(0)), "nothing works yet");
    flow
}

fn runner_stays_broken(world: &World) {
    infrastructure::runner_fails(&world.hub, "abc123", 7);
    let rerun = "POST /repos/acme/api/actions/runs/70/rerun-failed-jobs";
    world.hub.api.on(rerun, 403, json!({"message": "Unable to retry this workflow run"}));
}

fn no_repair_is_opened(world: &World) {
    world.hub.api.on(OPEN, 422, json!({"message": "not today"}));
}

fn a_coder_finds_the_base_broken(world: &World) {
    no_repair_is_opened(world);
    world.hub.api.on(RERUN, 403, json!({"message": "Resource not accessible by integration"}));
    world.visit("repair", |_| {
        let mut result = answer(false, json!({"coder": coder(None)}))?;
        result["work"]["blocked_by_repository"] = json!("clippy 1.101 refuses a.rs:3");
        Ok(result)
    });
}

/// `staging` passes every check, and so does the pull request.
fn works_again(flow: &Flow) {
    let hub = &flow.world.hub;
    let passed = |name: &str, id| with(lint(id, "success", -1), json!({"name": name}));
    hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": "tip2"}}));
    hub.checks("tip2", json!([passed("lint", 30), passed("test", 31)]));
    hub.checks("abc123", json!([passed("lint", 32), passed("test", 33)]));
    hub.compared("tip2", "abc123", 0);
}

async fn the_only_run(flow: &Flow) -> Run {
    let id = flow.all().await.remove(0).id;
    flow.store.runs().get(&id).await.unwrap().unwrap()
}

fn goes_on(world: &World) {
    world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
}

#[tokio::test]
async fn the_request_is_withdrawn_and_the_pull_request_continues() {
    for block in [runner_stays_broken as fn(&World), no_repair_is_opened, a_coder_finds_the_base_broken] {
        let flow = asking(block).await;
        let asked = the_only_run(&flow).await.id;
        works_again(&flow);
        goes_on(&flow.world);
        assert_eq!(flow.reconcile().await, (json!(0), json!(1)));
        flow.world.assert_visited();
        assert_eq!(flow.world.labels_of(7).await[2..], ["carrier-fixing", "carrier-approved"]);
        assert_eq!(flow.world.hub.api.calls(LABEL).await.len(), 1);
        let late = flow.runs.approve(&Caller::System, &asked, Decision::default()).await;
        assert!(late.is_err(), "nobody is asked any more");
        // One comment asked; nothing is said about the end of that run.
        assert_eq!(flow.world.comments().await.len(), 1, "{:?}", flow.world.comments().await);
        assert_eq!(flow.reconcile().await, (json!(0), json!(0)));
        let mut ended = flow.ended().await;
        ended.sort_by_key(|status| *status == RunStatus::Cancelled);
        assert_eq!(ended, [RunStatus::Completed, RunStatus::Cancelled]);
    }
}

/// Whoever rejects it wants to see to the pull request.
#[tokio::test]
async fn a_rejected_request_stays_with_the_person() {
    let flow = asking(runner_stays_broken).await;
    let asked = the_only_run(&flow).await.id;
    flow.runs.reject(&Caller::System, &asked, Decision::default()).await.unwrap();
    flow.runs.idle().await;
    works_again(&flow);
    assert_eq!(flow.reconcile().await, (json!(0), json!(0)));
    assert_eq!(flow.ended().await, [RunStatus::Rejected]);
    assert!(flow.world.hub.api.calls(LABEL).await.is_empty());
}

/// The run that went on did the work already.
#[tokio::test]
async fn an_approved_request_leads_to_no_second_run() {
    let flow = asking(runner_stays_broken).await;
    let run = the_only_run(&flow).await;
    works_again(&flow);
    goes_on(&flow.world);
    flow.world.hub.pulls(&[update(7, "abc123")]);
    let request = run.step_outputs["__interrupt__"][0]["request"].as_str().map(str::to_owned);
    flow.runs.approve(&Caller::System, &run.id, Decision { request, ..Decision::default() }).await.unwrap();
    flow.runs.idle().await;
    flow.world.assert_visited();
    assert_eq!(flow.reconcile().await, (json!(0), json!(0)));
    assert_eq!(flow.ended().await, [RunStatus::Completed]);
}

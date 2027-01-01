//! What `packs/github/fix-pull-requests.yaml` does when it needs a person: it
//! asks in Approvals and goes on with the answer.

use carrier_core::interrupt::Decision;
use carrier_core::ports::RunStarter;
use chrono::{Duration, Utc};

use super::infrastructure::{runner_fails, runner_is_repaired};
use super::*;

const SOLUTION: &str = "Hold lodash back at 4.17";

fn signed_in(reason: &str) -> Decision {
    Decision { reason: Some(reason.into()), approver_name: Some("Ann".into()), verified: true, ..Decision::default() }
}

/// Neither coder nor reviewer can settle it, and the coder knows a way.
fn stuck(world: &World) {
    world.visit("repair", |_| {
        let mut result = answer(false, json!({"coder": coder(None)}))?;
        result.insert("solution".into(), json!({"do_first": "Add the key", "solution": SOLUTION, "then": ""}));
        Ok(result)
    });
}

struct Asked {
    world: World,
    store: Store,
    runs: Arc<RunService>,
    id: String,
}

impl Asked {
    async fn by(world: World) -> Self {
        let payload = json!({"repo": "acme/api", "pr_number": 7, "installation_id": "42", "base_branch": "staging",
                             "pr_author": world.author, "head_branch": "bump"});
        let (store, runs, id) = world.begun(payload).await;
        Self { world, store, runs, id }
    }

    async fn run(&self) -> Run {
        self.runs.idle().await;
        self.store.runs().get(&self.id).await.unwrap().unwrap()
    }

    async fn card(&self) -> Object {
        self.runs.card(&self.id).await.unwrap().expect("nobody is asked")
    }

    /// On the request the run shows now, like the UI.
    async fn approve(&self, decision: Decision) -> Run {
        let shown = self.run().await.step_outputs["__interrupt__"][0]["request"].as_str().map(str::to_owned);
        let decision = Decision { request: shown, ..decision };
        self.runs.approve(&Caller::System, &self.id, decision).await.unwrap();
        self.run().await
    }
}

#[tokio::test]
async fn an_approved_solution_is_carried_out_and_has_to_pass() {
    let world = World::new(red()).await;
    stuck(&world);
    let asked = Asked::by(world).await;
    assert_eq!(asked.run().await.status, RunStatus::WaitingApproval);
    assert!(asked.world.released().await, "it looks as if somebody worked on it");
    let card = asked.card().await;
    assert_eq!(
        (&card["type"], &card["solution"], &card["do_first"]),
        (&json!("stuck"), &json!(SOLUTION), &json!("Add the key"))
    );
    assert_eq!((&card["head_sha"], &card["repository"]), (&json!("abc123"), &json!("acme/api")));
    assert!(card["question"].as_str().unwrap().contains("Which version do you want?"), "{card:?}");

    asked.world.visit("repair", |hub| {
        pushed(hub, "fixed");
        answer(true, json!({"coder": coder(Some("fixed")), "qa": qa("pass")}))
    });
    let run = asked.approve(signed_in("the key is there")).await;
    let expected = json!({"approved": true, "about": SOLUTION, "reason": "the key is there"});
    assert_eq!((run.status, &run.state["answer"]), (RunStatus::Completed, &expected));
    let label = format!("DELETE {REPO}/issues/7/labels/carrier%2Dneeds%2Dhuman");
    assert_eq!(asked.world.hub.api.calls(&label).await.len(), 1);
    assert_eq!(asked.world.labels().await, ["carrier-needs-human", "carrier-fixing", "carrier-approved"]);
    asked.world.assert_visited();
}

#[tokio::test]
async fn a_rejected_solution_leaves_the_pull_request_to_people() {
    let world = World::new(red()).await;
    stuck(&world);
    let asked = Asked::by(world).await;
    asked.runs.reject(&Caller::System, &asked.id, signed_in("we drop lodash")).await.unwrap();
    assert_eq!(asked.run().await.status, RunStatus::Rejected);
    // Nothing more is said, and the label stays.
    asked.world.asked("Which version do you want?").await;
    let label = format!("DELETE {REPO}/issues/7/labels/carrier%2Dneeds%2Dhuman");
    assert!(asked.world.hub.api.calls(&label).await.is_empty());
}

/// Every answer grants the loops of the workflow anew.
#[tokio::test]
async fn a_person_can_be_asked_as_often_as_they_answer() {
    let world = World::new(red()).await;
    (0..7).for_each(|_| stuck(&world));
    let asked = Asked::by(world).await;
    for round in 0..6 {
        let run = asked.approve(signed_in("again")).await;
        assert_eq!(run.status, RunStatus::WaitingApproval, "round {round}: {:?}", run.state.get("error"));
    }
    asked.world.assert_visited();
}

/// The head is the same, and so is the run: only the answer grants new reruns.
#[tokio::test]
async fn after_an_answer_about_the_runner_the_checks_run_again() {
    let world = World::new(red()).await;
    runner_fails(&world.hub, "abc123", 7);
    let (store, runs, workflow_id) = world.service().await;
    let id = "run-of-7".to_owned();
    let used_up: Vec<_> = [100, 80, 60].map(|ago| Utc::now() - Duration::minutes(ago)).into();
    world.hub.github.base_notes().write(&format!("early:acme/api:7:{id}:abc123"), &used_up).await.unwrap();
    let payload = json!({"repo": "acme/api", "pr_number": 7, "installation_id": "42", "base_branch": "staging",
                         "pr_author": world.author});
    let state = object(json!({ "trigger_payload": payload }));
    let request = StartRun { run_id: Some(id.clone()), workflow_id, state, ..StartRun::default() };
    runs.start_as(&Caller::System, request).await.unwrap();
    let asked = Asked { world, store, runs, id };
    assert_eq!(asked.run().await.status, RunStatus::WaitingApproval);
    assert!(asked.card().await["question"].as_str().unwrap().contains("ran them again 3 times"));
    assert_eq!(asked.world.retries().await, 0);

    runner_is_repaired(&asked.world.hub, "abc123");
    asked.world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    let run = asked.approve(signed_in("git-lfs is installed")).await;
    assert_eq!((run.status, asked.world.retries().await), (RunStatus::Completed, 1), "{:?}", run.state.get("error"));
    asked.world.assert_visited();
}

/// They were asked for more already.
#[tokio::test]
async fn whoever_refuses_more_tokens_is_not_asked_again() {
    let world = World::new(red()).await;
    world.visit("repair", |_| {
        let mut result = answer(false, json!({"coder": coder(None)}))?;
        result["work"]["budget_exceeded"] = json!(true);
        Ok(result)
    });
    let run = world.run().await;
    assert_eq!(run.status, RunStatus::Completed);
    world.asked("Which version do you want?").await;
}

/// The rules allow new versions only.
fn wants_a_cache(world: &World) {
    world.proposes("run: npm test", "run: npm ci && npm test");
}

#[tokio::test]
async fn an_edit_the_rules_forbid_is_committed_once_a_known_person_approves_it() {
    let world = World::needing_node_24().await;
    wants_a_cache(&world);
    let asked = Asked::by(world).await;
    let card = asked.card().await;
    assert!(card["diff"].as_str().unwrap().contains("+      - run: npm ci && npm test"), "{card:?}");
    assert_eq!((&card["login_required"], &card["head_sha"]), (&json!(true), &json!("abc123")));

    // An open link, a tool or an unsigned click.
    let anybody = Decision { approver_name: Some("Ann".into()), ..Decision::default() };
    let refused = asked.runs.approve(&Caller::System, &asked.id, anybody).await.unwrap_err();
    assert!(refused.to_string().contains("sign in"), "{refused}");
    assert_eq!(asked.run().await.status, RunStatus::WaitingApproval);
    assert!(asked.world.commits().await.is_empty());

    asked.world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    let run = asked.approve(signed_in("fine")).await;
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.state);
    let commits = asked.world.commits().await;
    assert!(commits.len() == 1 && commits[0]["message"].as_str().unwrap().contains("Approved in carrier by Ann"));
    assert_eq!(asked.world.labels().await.last().unwrap(), "carrier-approved");
}

/// The approval names one difference, on one commit.
#[tokio::test]
async fn an_approval_is_worth_nothing_for_another_commit() {
    let world = World::needing_node_24().await;
    wants_a_cache(&world);
    let asked = Asked::by(world).await;
    pushed(&asked.world.hub, "newer");
    wants_a_cache(&asked.world);
    asked.world.visit("validate", |_| answer(false, json!({"qa": qa("fail")})));
    let run = asked.approve(signed_in("fine")).await;
    assert!(asked.world.commits().await.is_empty(), "{:?}", run.status);
}

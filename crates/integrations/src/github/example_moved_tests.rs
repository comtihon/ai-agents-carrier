//! A base branch that moves on while agents work in
//! `packs/github/fix-pull-requests.yaml`.

use super::*;

/// Pull request 7 is in conflict with `staging` from the beginning.
async fn conflicting(workflow: &'static str) -> World {
    let world = World { workflow, ..World::new(green()).await };
    world.hub.head("abc123", json!(false));
    world.hub.compared("tip", "abc123", 1);
    world
}

/// The coder solved the conflict with `before`. Then `staging` moved to `tip`,
/// which conflicts with the new head `sha`.
fn moved(hub: &Hub, before: &str, sha: &str, tip: &str) {
    hub.head(sha, json!(false));
    hub.checks(sha, green());
    hub.checks(tip, green());
    hub.files(sha, &[("a", FILE, "2\n")]);
    hub.files(tip, &[("a", FILE, "4\n")]);
    hub.compared(before, sha, 0);
    hub.compared(tip, sha, 1);
    hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": tip}}));
}

/// The validator turned it down until nobody was allowed to try again.
fn turned_down(head: &str) -> Result<Object, NodeError> {
    let mut result = answer(false, json!({"coder": coder(Some(head)), "qa": qa("fail")}))?;
    result["work"]["explanation"] = json!("The branch conflicts with staging.");
    Ok(result)
}

#[tokio::test]
async fn work_that_the_base_branch_overtook_begins_again() {
    for workflow in broken_base::all_workflows() {
        let world = conflicting(workflow).await;
        world.visit("repair", |hub| {
            moved(hub, "tip", "first", "tip2");
            turned_down("first")
        });
        world.visit("repair", |hub| {
            pushed(hub, "second");
            hub.compared("tip2", "second", 0);
            answer(true, json!({"coder": coder(Some("second")), "qa": qa("pass")}))
        });
        assert_eq!(world.run().await.status, RunStatus::Completed);
        assert_eq!((world.labels().await, world.comments().await), (vec!["carrier-approved".to_owned()], vec![]));
    }
}

#[tokio::test]
async fn a_base_branch_that_never_rests_ends_with_a_person_and_not_with_a_failure() {
    let world = conflicting(EXAMPLE).await;
    for (n, before) in ["tip", "tip1", "tip2"].into_iter().enumerate() {
        world.visit("repair", move |hub| {
            let head = format!("head{}", n + 1);
            moved(hub, before, &head, &format!("tip{}", n + 1));
            turned_down(&head)
        });
    }
    assert_eq!(world.run().await.status, world.left_to_a_person());
    assert_eq!(world.labels().await, ["carrier-needs-human"]);
    let why = "The branch conflicts with staging.\n\nstaging moved on during the work, and this pull request \
               conflicts with it now.";
    assert_eq!(world.comments().await, [format!("carrier needs a person for this pull request. {why}")]);
}

/// The checkout of `test` fails on `sha`, and passes when it runs again.
fn flaky(hub: &Hub, sha: &str, id: u64) {
    infrastructure::runner_fails(hub, sha, id);
    infrastructure::runner_is_repaired(hub, sha);
}

/// `staging` moved to `tip`, which `head` lacks, and a test fails now. GitHub
/// merges it into the branch, and on that commit, `next`, the runner fails.
fn moved_with_red_checks(hub: &Hub, head: &str, tip: &str, next: &str, id: u64) {
    hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": tip}}));
    hub.files(tip, &[("a", FILE, "1\n"), ("b", FILE, tip)]);
    hub.checks(tip, green());
    hub.checks(head, red());
    hub.compared(tip, head, 1);
    hub.compared(tip, next, 0);
    hub.commit(next, "Merge staging");
    flaky(hub, next, id);
    let mut merged = with(pull(), json!({"mergeable": true}));
    merged["head"]["sha"] = json!(next);
    hub.api.when(&format!("PUT {REPO}/pulls/7/update-branch"), &format!("GET {REPO}/pulls/7"), 200, merged);
}

/// Every try passes the steps in front of the agents again, and every new
/// commit has the bad luck to lose its runner once.
#[tokio::test]
async fn checks_that_run_again_in_every_try_do_not_fail_the_run() {
    for workflow in broken_base::all_workflows() {
        let world = World { workflow, ..World::new(green()).await };
        flaky(&world.hub, "abc123", 20);
        for (n, head) in (1..).zip(["abc123", "next1", "next2"]) {
            world.visit("validate", move |hub| {
                moved_with_red_checks(hub, head, &format!("tip{n}"), &format!("next{n}"), 20 + n);
                answer(false, json!({"qa": qa("unclear")}))
            });
        }
        let run = world.run().await;
        assert_eq!(run.status, world.left_to_a_person(), "{:?}", run.state.get("error"));
        assert_eq!((world.labels().await, world.retries().await), (vec!["carrier-needs-human".to_owned()], 3));
        let asked = "carrier needs a person for this pull request. Which version do you want?\n\nstaging moved on \
                     during the work, and this pull request has failing checks and lacks its new commits now.";
        assert_eq!(world.comments().await, [asked]);
    }
}

/// The runner also fails on what the coder pushed, which takes a round of the
/// sync each time: both new tries still happen.
#[tokio::test]
async fn checks_of_the_coders_commits_that_run_again_leave_both_tries() {
    for workflow in broken_base::all_workflows() {
        let world = conflicting(workflow).await;
        for (n, before) in (1..).zip(["tip", "tip1", "tip2"]) {
            let head = format!("head{n}");
            world.visit("repair", {
                let head = head.clone();
                move |hub| {
                    pushed(hub, &head);
                    hub.compared(before, &head, 0);
                    flaky(hub, &head, 30 + n);
                    answer(false, json!({"coder": coder(Some(&head)), "qa": qa("unclear")}))
                }
            });
            world.visit("validate", move |hub| {
                moved(hub, before, &head, &format!("tip{n}"));
                answer(false, json!({"qa": qa("unclear")}))
            });
        }
        let run = world.run().await;
        assert_eq!((run.status, world.retries().await), (world.left_to_a_person(), 3));
        world.asked("Which version do you want?").await;
    }
}

/// Rounds that something else used up are missing here: it asks, too.
#[tokio::test]
async fn it_never_runs_into_the_limit_of_the_sync() {
    let world = World::new(green()).await;
    for head in ["one", "two", "three", "four"] {
        world.visit("validate", move |hub| {
            pushed(hub, head);
            answer(true, json!({"qa": qa("pass")}))
        });
    }
    world.visit("validate", |hub| {
        moved(hub, "tip", "four", "tip2");
        answer(false, json!({"qa": qa("unclear")}))
    });
    assert_eq!(world.run().await.status, world.left_to_a_person());
    world.asked("Which version do you want?").await;
}

#[tokio::test]
async fn what_the_base_branch_did_not_cause_is_for_a_person_at_once() {
    for workflow in broken_base::all_workflows() {
        // It moved, and nothing is wrong with that.
        let world = World { workflow, ..World::new(green()).await };
        world.visit("validate", |hub| {
            moved(hub, "tip", "abc123", "tip2");
            hub.head("abc123", json!(true));
            answer(false, json!({"qa": qa("unclear")}))
        });
        world.run().await;
        // Nothing follows the question, where nothing is to be said about the base branch.
        let asked = "carrier needs a person for this pull request. Which version do you want?";
        assert_eq!(
            (world.labels().await, world.comments().await),
            (vec!["carrier-needs-human".into()], vec![asked.into()])
        );

        // The conflict was there before, and the coder did not solve it.
        let world = conflicting(workflow).await;
        world.visit("repair", |_| turned_down("abc123"));
        world.run().await;
        world.asked("The branch conflicts with staging.").await;
    }
}

#[tokio::test]
async fn the_token_budget_is_the_limit_of_all_tries() {
    let world = conflicting(EXAMPLE).await;
    world.visit("repair", |hub| {
        moved(hub, "tip", "first", "tip2");
        let mut result = turned_down("first")?;
        result["work"]["budget_exceeded"] = json!(true);
        Ok(result)
    });
    world.run().await;
    world.asked("The branch conflicts with staging.").await;
}

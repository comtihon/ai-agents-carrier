//! `packs/github/review-pull-requests.yaml`: what becomes of a verdict.

use super::*;

const REVIEW: &str = include_str!("../../packs/github/review-pull-requests.yaml");

/// What the step says when the two reviewers answered like that. `null`: one
/// gave no answer.
fn answers(review: Value, bugs: Value) -> Result<Object, NodeError> {
    let approved = [&review, &bugs].iter().all(|output| output["verdict"] == "pass");
    let jobs = json!({"review": {"output": review}, "bugs": {"output": bugs}});
    Ok(object(json!({"review": {"jobs": jobs}, "approved": approved})))
}

fn says(verdict: &str, summary: &str, feedback: &str) -> Value {
    json!({"verdict": verdict, "summary": summary, "feedback": feedback})
}

/// The validator decides; the bug spotter found nothing.
pub(super) fn verdict(verdict: &str, feedback: &str) -> Result<Object, NodeError> {
    answers(says(verdict, "Adds a button.", feedback), says("pass", "No bugs found.", ""))
}

/// The text of the approval after [`verdict`] `pass`.
pub(super) const APPROVAL: &str = "Adds a button.\n\nNo bugs found.";

impl World {
    pub(super) async fn reviewing(checks: Value) -> Self {
        let world = Self { workflow: REVIEW, author: "ada", ..Self::new(checks).await };
        world.hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, json!([])).on(
            &format!("POST {REPO}/pulls/7/reviews"),
            200,
            json!({"id": 5}),
        );
        world
    }

    /// Event, commit and text of what was posted.
    pub(super) async fn posted(&self) -> Vec<(String, String, String)> {
        let of = |body: &Value| {
            ["event", "commit_id", "body"].map(|key| body[key].as_str().unwrap_or_default().to_owned()).into()
        };
        self.hub.api.bodies(&format!("POST {REPO}/pulls/7/reviews")).await.iter().map(of).collect()
    }
}

#[tokio::test]
async fn what_the_reviewer_passed_is_approved_for_its_commit() {
    let world = World::reviewing(green()).await;
    world.visit("review", |_| verdict("pass", ""));
    let run = world.run().await;
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.state);
    assert_eq!(world.posted().await, [("APPROVE".into(), "abc123".into(), APPROVAL.into())]);
    assert!(world.labels().await.is_empty() && world.comments().await.is_empty());
}

#[tokio::test]
async fn findings_request_changes_and_a_review_without_a_verdict_does_not() {
    for (answer, event) in [("fail", "REQUEST_CHANGES"), ("unclear", "COMMENT")] {
        let world = World::reviewing(green()).await;
        world.visit("review", move |_| verdict(answer, "a.rs:3 panics"));
        world.run().await;
        assert_eq!(world.posted().await, [(event.into(), "abc123".into(), "a.rs:3 panics".into())]);
    }
}

/// What the agent said about the old commit is not used for the new one.
#[tokio::test]
async fn a_push_during_the_review_is_reviewed_by_the_same_run() {
    for answer in ["pass", "fail"] {
        let world = World::reviewing(green()).await;
        world.visit("review", move |hub| {
            pushed(hub, "newer");
            verdict(answer, "a.rs:3 panics")
        });
        world.visit("review", |_| verdict("pass", ""));
        let run = world.run().await;
        assert_eq!(run.status, RunStatus::Completed);
        assert_eq!(world.posted().await, [("APPROVE".into(), "newer".into(), APPROVAL.into())]);
    }
}

/// Neither approved nor handed to a person: a fix starts a new review.
#[tokio::test]
async fn red_checks_hold_the_approval_back() {
    let world = World::reviewing(red()).await;
    world.visit("review", |_| verdict("pass", ""));
    world.run().await;
    let posted = world.posted().await;
    assert_eq!((posted.len(), posted[0].0.as_str()), (1, "COMMENT"));
    assert!(posted[0].2.contains("once its checks are green"), "{posted:?}");
    assert!(posted[0].2.contains("Checks: red") && posted[0].2.contains("Adds a button."), "{posted:?}");
    assert!(world.labels().await.is_empty());
}

/// What carrier asked for blocks until a review passes, also when the approval
/// then waits for the checks.
#[tokio::test]
async fn only_a_review_that_passed_ends_an_earlier_request_for_changes() {
    for (answer, lifted) in [("pass", 1), ("unclear", 0), ("fail", 0)] {
        let world = World::reviewing(red()).await;
        let given = json!([{"id": 4, "user": {"login": "carrier-test[bot]"}, "state": "CHANGES_REQUESTED", "commit_id": "old"}]);
        let dismissal = format!("PUT {REPO}/pulls/7/reviews/4/dismissals");
        world.hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, given).on(&dismissal, 200, json!({}));
        world.visit("review", move |_| verdict(answer, "a.rs:3 panics"));
        world.run().await;
        assert_eq!((world.posted().await.len(), world.hub.api.calls(&dismissal).await.len()), (1, lifted), "{answer}");
    }
}

/// The job `github.reconcile` starts failed runs again.
#[tokio::test]
async fn a_review_that_did_not_happen_fails_the_run() {
    let world = World::reviewing(green()).await;
    world.visit("review", |_| verdict("unclear", ""));
    let run = world.run().await;
    assert_eq!((run.status, world.posted().await.len()), (RunStatus::Failed, 0));
    assert!(world.labels().await.is_empty() && world.comments().await.is_empty());
}

#[tokio::test]
async fn one_of_the_two_reviewers_is_enough_to_request_changes() {
    let good = || says("pass", "Adds a button.", "");
    let bad = |feedback: &str| says("fail", "Adds a button.", feedback);
    for (review, bugs, text) in [
        (good(), bad("a.rs:3: bug: panics."), "a.rs:3: bug: panics."),
        (bad("It is not tested."), good(), "It is not tested."),
        (bad("It is not tested."), bad("a.rs:3: bug: panics."), "It is not tested.\n\na.rs:3: bug: panics."),
        (Value::Null, bad("a.rs:3: bug: panics."), "a.rs:3: bug: panics."),
        (bad("It is not tested."), Value::Null, "It is not tested."),
    ] {
        let world = World::reviewing(green()).await;
        world.visit("review", move |_| answers(review, bugs));
        world.run().await;
        assert_eq!(world.posted().await, [("REQUEST_CHANGES".into(), "abc123".into(), text.into())]);
    }
}

/// Whichever of them it is, and even if the step called the work approved.
#[tokio::test]
async fn a_missing_verdict_never_approves() {
    let good = || says("pass", "Adds a button.", "");
    let unclear = || says("unclear", "", "I cannot read it.");
    for (review, bugs, posted) in [
        (good(), unclear(), true),
        (unclear(), good(), true),
        (good(), Value::Null, false),
        (Value::Null, good(), false),
        (Value::Null, Value::Null, false),
        (good(), json!({}), false),
    ] {
        let world = World::reviewing(green()).await;
        let of = format!("{review} {bugs}");
        world.visit("review", move |_| {
            let mut state = answers(review, bugs)?;
            state.insert("approved".into(), json!(true));
            Ok(state)
        });
        let run = world.run().await;
        let expected = [("COMMENT".to_owned(), "abc123".to_owned(), "I cannot read it.".to_owned())];
        assert_eq!(world.posted().await, expected[..usize::from(posted)], "{of}");
        // Without anything to say the run fails, and `github.reconcile` repeats it.
        assert_eq!(run.status, if posted { RunStatus::Completed } else { RunStatus::Failed }, "{of}");
    }
    // A job that is not there at all, as in an edited workflow.
    let world = World::reviewing(green()).await;
    world.visit("review", |_| {
        Ok(object(json!({"review": {"jobs": {"review": {"output": {"verdict": "pass"}}}}, "approved": true})))
    });
    let run = world.run().await;
    assert_eq!((run.status, world.posted().await.len()), (RunStatus::Failed, 0));
}

/// Both passed, but the step is not done: nobody may take that for a yes.
#[tokio::test]
async fn two_verdicts_without_the_steps_approval_are_not_enough() {
    let world = World::reviewing(green()).await;
    world.visit("review", |_| {
        let mut state = verdict("pass", "Something is open.")?;
        state.insert("approved".into(), json!(false));
        Ok(state)
    });
    world.run().await;
    assert_eq!(world.posted().await, [("COMMENT".into(), "abc123".into(), "Something is open.".into())]);
}

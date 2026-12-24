//! Validators send work back without asking the model.

use carrier_core::model::RunStatus;
use carrier_core::{json, Value};
use carrier_dynamic::outcome::JobOutcome;

use crate::support::*;

#[tokio::test]
async fn a_verdict_sends_the_work_back() {
    let verdict = |more| with(json!({"verdict": "fail", "feedback": "needs tests"}), more);
    let crashed = JobOutcome { output: finished(verdict(json!({}))).output, ..failed("agent exited 1") };
    for outcome in [
        finished(verdict(json!({"handback_to": ["a"]}))),
        finished(verdict(json!({}))),
        // To itself: that would change nothing.
        finished(verdict(json!({"handback_to": ["test"]}))),
        // The verdict counts, whatever became of the attempt.
        crashed,
    ] {
        let world = World::new().await;
        world.model.will(add(&[research("find", &[]), code("a", &["find"]), check("test", &["a"])]));
        world.model.will(finish());
        world.workers.will("test", outcome);
        let run = world.run(json!({})).await;
        completed(&run);
        assert_eq!(world.workers.order(), ["find", "a", "test", "a", "test"]);
        assert_eq!((reasons(&run, "a"), world.model.asked()), (vec!["initial", "rewind"], 2));
        let second = world.workers.input("a", 2);
        assert!(second["notes"].to_string().contains("needs tests"), "{second}");
        assert!(second["instructions"].as_str().unwrap().contains("reworking a previous submission"));
        assert_eq!((record(&run).review_rounds["a"], record(&run).rearrangements), (1, 0));
    }
}

#[tokio::test]
async fn every_validator_looks_at_reworked_code() {
    let world = World::new().await;
    world.model.will(add(&[code("a", &[]), check("one", &["a"]), check("two", &["a"])]));
    world.model.will(finish());
    world.workers.will("two", finished(json!({"verdict": "fail", "feedback": "x"})));
    world.workers.hold("two");
    let id = world.start(json!({})).await;
    eventually("one has passed", || async {
        let run = world.get(&id).await;
        run.dynamic.contains_key(STEP) && record(&run).job("one").is_some_and(|j| j.output().is_some())
    })
    .await;
    world.workers.release("two");
    completed(&world.settled(&id).await);
    assert_eq!(["a", "one", "two"].map(|job| world.workers.ran(job)), [2, 2, 2]);
}

#[tokio::test]
async fn a_crashed_validator_is_only_retried() {
    let world = World::new().await;
    world.model.will(add(&[code("a", &[]), check("test", &["a"])]));
    world.model.will(finish());
    world.workers.will("test", failed("agent crashed"));
    let run = world.run(json!({})).await;
    completed(&run);
    assert_eq!((world.workers.ran("a"), reasons(&run, "test")), (1, vec!["initial", "retry"]));
}

#[tokio::test]
async fn reviews_that_lead_nowhere_are_escalated() {
    let rejects = || finished(json!({"verdict": "fail", "feedback": "still wrong"}));
    let pushed = |sha| finished(json!({"summary": "v", "head_sha": sha}));
    let nothing = finished(json!({"summary": "v"}));
    // Outcomes of the code job, what it depends on, and what is said.
    let cases = [
        ("rounds", vec![], vec!["a"], "a"),
        ("same commit", vec![pushed("abc123"), pushed("abc123")], vec!["a"], "abc123"),
        ("no commit", vec![pushed("abc123"), nothing], vec!["a"], "head_sha"),
        ("nobody to send it to", vec![], vec![], "no execution targets"),
    ];
    for (case, outcomes, after, expected) in cases {
        for automation in ["bypass", "auto"] {
            let world = World::new().await;
            world.model.will(add(&[code("a", &[]), check("test", &after)]));
            world.model.will(json!({"kind": "fail", "text": "giving up"}));
            outcomes.iter().for_each(|o| world.workers.will("a", o.clone()));
            (0..5).for_each(|_| world.workers.will("test", rejects()));
            let limits = json!({"max_review_rounds": 1});
            let run = world.run(json!({"automation": automation, "limits": limits})).await;
            let record = record(&run);
            if automation == "bypass" {
                assert_eq!((run.status, world.model.asked()), (RunStatus::Completed, 1), "{case}");
                let question = record.needs_human_question.unwrap();
                assert!(question.contains(expected), "{case}: {question}");
            } else {
                assert_eq!((run.status, record.needs_human), (RunStatus::Failed, false), "{case}");
                assert!(world.model.prompt(1).contains(expected), "{case}");
            }
        }
    }
}

#[tokio::test]
async fn a_handoff_to_the_next_job_is_a_note() {
    for (delegate, asks_for_help) in [
        ("test should rerun the build on abc", false),
        ("tester: check the final diff on abc", false),
        ("None", false),
        ("how does X stream?", true),
    ] {
        let world = World::new().await;
        world.model.will(add(&[code("a", &[]), check("test", &["a"])]));
        if asks_for_help {
            world.model.will(act("answer", "a", "in chunks"));
        }
        world.model.will(finish());
        world.workers.will("a", finished(json!({"summary": "v", "head_sha": "abc", "delegate": delegate})));
        completed(&world.run(json!({})).await);
        assert_eq!(world.workers.ran("a"), if asks_for_help { 2 } else { 1 }, "{delegate}");
        let noted = world.workers.input("test", 1).get("notes").is_some_and(|n| n.to_string().contains(delegate));
        assert_eq!(noted, !asks_for_help && delegate != "None", "{delegate}");
    }
}

#[tokio::test]
async fn a_problem_of_the_repository_is_reported_and_not_worked_on() {
    let why = "`make lint` fails on main, too: the runner has no node";
    let pushed = finished(json!({"summary": "v", "head_sha": "abc1234"}));
    let same = finished(json!({"summary": "v", "head_sha": "abc1234", "outside_change": why}));
    let nothing = finished(json!({"summary": "v", "outside_change": why}));
    for (outcomes, validated) in
        [(vec![nothing.clone()], 0), (vec![pushed.clone(), nothing], 1), (vec![pushed, same], 1)]
    {
        for automation in ["bypass", "auto"] {
            let world = World::new().await;
            world.model.will(add(&[code("a", &[]), check("test", &["a"])]));
            outcomes.iter().for_each(|o| world.workers.will("a", o.clone()));
            world.workers.will("test", finished(json!({"verdict": "fail", "feedback": "lint is red"})));
            let mapping = json!({"approved": "ok", "needs_human": "blocked", "blocked_by_repository": "repository"});
            let run = world.run(json!({"automation": automation, "output_mapping": mapping})).await;
            completed(&run);
            assert_eq!((world.workers.ran("a"), world.workers.ran("test")), (outcomes.len(), validated));
            assert_eq!((&run.state["ok"], &run.state["blocked"]), (&json!(false), &json!(false)));
            assert_eq!((&run.state["repository"], world.model.asked()), (&json!(why), 1));
            assert_eq!(result(&run)["blocked_by_repository"], why);
        }
    }
}

#[tokio::test]
async fn a_reason_next_to_a_new_commit_or_without_words_changes_nothing() {
    for (sha, why) in [("def5678", "main is red, too"), ("def5678", "none"), ("def5678", "true")] {
        let world = World::new().await;
        world.model.will(add(&[code("a", &[]), check("test", &["a"])]));
        world.model.will(finish());
        world.workers.will("a", finished(json!({"head_sha": "abc1234", "outside_change": "n/a"})));
        world.workers.will("test", finished(json!({"verdict": "fail", "feedback": "x"})));
        world.workers.will("a", finished(json!({"head_sha": sha, "outside_change": why})));
        world.workers.will("test", finished(json!({"verdict": "pass"})));
        let run = world.run(json!({})).await;
        completed(&run);
        assert_eq!((world.workers.ran("test"), &result(&run)["blocked_by_repository"]), (2, &json!(null)));
        assert_eq!((&result(&run)["validated_head_sha"], &result(&run)["approved"]), (&json!(sha), &json!(true)));
    }
}

#[tokio::test]
async fn only_a_pass_of_the_last_commit_counts() {
    let pushed = |sha| finished(json!({"summary": "v", "head_sha": sha}));
    let says = |verdict| finished(json!({"verdict": verdict}));
    let world = |plan: Value, outcomes: Vec<(&'static str, JobOutcome)>| async move {
        let world = World::new().await;
        outcomes.into_iter().for_each(|(job, outcome)| world.workers.will(job, outcome));
        let run = world.run(json!({"plan": plan})).await;
        completed(&run);
        (result(&run)["validated_head_sha"].clone(), result(&run)["approved"].clone())
    };
    let one = json!([code("a", &[]), check("test", &["a"])]);
    let passed = world(one.clone(), vec![("a", pushed("aaaaaaa1")), ("test", says("pass"))]).await;
    assert_eq!(passed, (json!("aaaaaaa1"), json!(true)));
    // Neither a pass nor a fail.
    let unclear = world(one.clone(), vec![("a", pushed("aaaaaaa1")), ("test", says("probably"))]).await;
    assert_eq!(unclear, (json!(null), json!(false)));
    // A later validation without a verdict: the older pass is no longer the last word.
    let twice = json!([code("a", &[]), check("test", &["a"]), check("again", &["test"])]);
    let silent = finished(json!({"summary": "looked at it"}));
    let mute = world(twice, vec![("a", pushed("aaaaaaa1")), ("test", says("pass")), ("again", silent)]).await;
    assert_eq!(mute, (json!(null), json!(false)));
    // No commit, no claim about one.
    assert_eq!(world(one, vec![("test", says("pass"))]).await, (json!(null), json!(true)));
    // Pushed after the validation.
    let late = json!([code("a", &[]), check("test", &["a"]), code("b", &["test"])]);
    let stale = vec![("a", pushed("aaaaaaa1")), ("test", says("pass")), ("b", pushed("bbbbbbb2"))];
    assert_eq!(world(late, stale).await, (json!("aaaaaaa1"), json!(false)));
    // Pushed by a job the validator knows nothing of.
    let apart = json!([code("b", &[]), code("a", &[]), check("test", &["a"]), research("end", &["b", "test"])]);
    let other = vec![("a", pushed("aaaaaaa1")), ("test", says("pass"))];
    assert_eq!(world(apart, other).await, (json!("aaaaaaa1"), json!(true)));
    // Nobody validated.
    let alone = world(json!([code("a", &[])]), vec![("a", pushed("aaaaaaa1"))]).await;
    assert_eq!(alone, (json!(null), json!(false)));
}

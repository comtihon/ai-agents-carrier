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

/// The coder gets what all of them found at once, and nothing that waits for
/// their answers starts before.
#[tokio::test]
async fn validators_answer_together() {
    let fails = |feedback: &str| finished(json!({"verdict": "fail", "feedback": feedback}));
    let passes = || finished(json!({"verdict": "pass"}));
    for (slow, found) in [(fails("no tests"), vec!["off by one", "no tests"]), (passes(), vec!["off by one"])] {
        // One at a time, too: the second has not even started when the first answers.
        for parallel in [4, 1] {
            let world = World::new().await;
            let plan =
                json!([code("a", &[]), check("bugs", &["a"]), check("qa", &["a"]), code("end", &["bugs", "qa"])]);
            world.workers.will("bugs", fails("off by one"));
            world.workers.will("qa", slow.clone());
            world.workers.hold("qa");
            let limits = json!({"max_parallel": parallel, "max_review_rounds": 1});
            let id = world.start(json!({"plan": plan, "automation": "bypass", "limits": limits})).await;
            world.started("qa", 1).await;
            eventually("bugs has answered", || async {
                let run = world.get(&id).await;
                run.dynamic.contains_key(STEP) && record(&run).rejections.len() == 1
            })
            .await;
            assert_eq!(["a", "end"].map(|job| world.workers.ran(job)), [1, 0]);
            world.workers.release("qa");
            let run = world.settled(&id).await;
            completed(&run);
            assert_eq!(["a", "bugs", "qa", "end"].map(|job| world.workers.ran(job)), [2, 2, 2, 1]);
            let notes = world.workers.input("a", 2)["notes"].to_string();
            assert!(found.iter().all(|what| notes.contains(what)), "{notes}");
            // One round, however many turned it down.
            let record = record(&run);
            assert_eq!((record.review_rounds["a"], record.needs_human, record.rejections.len()), (1, false, 0));
        }
    }
}

/// Nobody in the step can repair it: the workflow gets all answers.
#[tokio::test]
async fn validators_without_a_coder_are_all_heard() {
    for first in ["bugs", "qa"] {
        let world = World::new().await;
        let second = if first == "bugs" { "qa" } else { "bugs" };
        for job in ["bugs", "qa"] {
            world.workers.will(job, finished(json!({"verdict": "fail", "feedback": format!("{job} found this")})));
        }
        world.workers.hold(second);
        let plan = json!([check("bugs", &[]), check("qa", &[])]);
        let id = world.start(json!({"plan": plan, "automation": "bypass"})).await;
        eventually("the first has answered", || async {
            let run = world.get(&id).await;
            run.dynamic.contains_key(STEP) && record(&run).rejections.len() == 1
        })
        .await;
        world.workers.release(second);
        let run = world.settled(&id).await;
        let (result, question) = (result(&run), record(&run).needs_human_question.unwrap());
        for job in ["bugs", "qa"] {
            assert_eq!(result["jobs"][job]["output"]["verdict"], "fail", "{result}");
            assert!(question.contains(&format!("{job} found this")), "{question}");
        }
    }
}

/// A validator that crashes for good is no reason to keep the answer of another.
#[tokio::test]
async fn a_validator_that_never_answers_holds_up_nobody() {
    let world = World::new().await;
    world.workers.will("bugs", finished(json!({"verdict": "fail", "feedback": "off by one"})));
    world.workers.will("qa", failed("agent crashed"));
    world.model.will(finish());
    let plan = json!([code("a", &[]), check("bugs", &["a"]), check("qa", &["a"])]);
    let run = world.run(json!({"plan": plan, "limits": {"max_retries": 0}})).await;
    completed(&run);
    assert_eq!(["a", "bugs", "qa"].map(|job| world.workers.ran(job)), [2, 2, 2]);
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
    // Outcomes of the code job, what it depends on, and what is said.
    let cases = [
        ("rounds", vec![], vec!["a"], "a"),
        ("same commit", vec![pushed("abc123"), pushed("abc123")], vec!["a"], "still wrong"),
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

/// Its agent ended with "a person has to decide", so the attempt failed. What it
/// says about the work is still what the step returns, for routes and comments.
#[tokio::test]
async fn the_reason_of_a_validator_that_asks_for_a_person_is_kept() {
    let output = |verdict| json!({"verdict": verdict, "feedback": "the release was hijacked", "handback_to": []});
    let ended = |verdict| {
        let output = finished(output(verdict)).output;
        JobOutcome { output, needs_human: true, ..failed("a person has to decide") }
    };
    for (verdict, kept) in [("fail", output("fail")), ("pass", Value::Null)] {
        let world = World::new().await;
        world.workers.will("guard", ended(verdict));
        let run = world.run(json!({"automation": "bypass", "plan": [check("guard", &[])]})).await;
        assert_eq!((run.status, &result(&run)["status"]), (RunStatus::Completed, &json!("needs_human")));
        let (result, guard) = (result(&run), &result(&run)["jobs"]["guard"]);
        assert_eq!((&guard["output"], &guard["status"]), (&kept, &json!("cancelled")), "{verdict}");
        assert_eq!((&result["needs_human"], &result["approved"]), (&json!(true), &json!(false)), "{verdict}");
    }
}

/// The validator may have been wrong, or a check that failed passes now: no
/// reason to call a person.
#[tokio::test]
async fn without_a_new_commit_the_validator_decides_again() {
    let first = json!({"summary": "done", "head_sha": "abc123"});
    for sha in [json!("abc123"), Value::Null] {
        let world = World::new().await;
        world.model.will(add(&[code("a", &[]), check("test", &["a"])]));
        world.model.will(finish());
        world.workers.will("a", finished(first.clone()));
        world.workers.will("a", finished(json!({"summary": "the test was flaky", "head_sha": sha})));
        world.workers.will("test", finished(json!({"verdict": "fail", "feedback": "a test fails"})));
        world.workers.will("test", finished(json!({"verdict": "pass"})));
        let run = world.run(json!({"automation": "bypass"})).await;
        completed(&run);
        assert_eq!(world.workers.order(), ["a", "test", "a", "test"], "{sha}");
        assert!(!record(&run).needs_human && result(&run)["approved"] == true, "{sha}: {:?}", result(&run));
        let notes = world.workers.input("test", 2)["notes"].to_string();
        assert!(notes.contains("the test was flaky") && notes.contains("decide again"), "{notes}");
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

/// A coder names the commit it was shown, although it pushed nothing.
#[tokio::test]
async fn the_commit_of_the_request_is_no_new_one() {
    let why = "main is red, too";
    for (sha, validated) in [("abc1234", 0), ("def5678", 1)] {
        let world = World::new().await;
        world.model.will(add(&[code("a", &[]), check("test", &["a"])]));
        world.model.will(finish());
        world.workers.will("a", finished(json!({"summary": "v", "head_sha": sha, "outside_change": why})));
        world.workers.will("test", finished(json!({"verdict": "pass"})));
        let run = world.run(json!({"request_template": "Pull request 7. Head: abc1234"})).await;
        completed(&run);
        assert_eq!(world.workers.ran("test"), validated, "{sha}");
        assert_eq!(result(&run)["blocked_by_repository"], if validated == 0 { json!(why) } else { json!(null) });
    }
}

#[tokio::test]
async fn a_proposed_change_ends_the_step_for_others_to_decide() {
    let edit = json!({"path": "ci/build.yml", "find": "22", "replace": "24", "all": false});
    let change = json!({"reason": "the build still uses the old version", "edits": [edit]});
    let says = |more: Value| finished(with(json!({"summary": "v", "proposed_change": change.clone()}), more));
    let pushed = finished(json!({"summary": "v", "head_sha": "abc1234"}));
    for (outcomes, validated) in [
        (vec![says(json!({}))], 0),
        // The rest of the work is pushed. It is not complete without the change.
        (vec![says(json!({"head_sha": "abc1234"}))], 0),
        (vec![pushed, says(json!({"head_sha": "def5678"}))], 1),
        // It wins, because it says what can be done.
        (vec![says(json!({"outside_change": "I may not push ci/build.yml"}))], 0),
    ] {
        let world = World::new().await;
        world.model.will(add(&[code("a", &[]), check("test", &["a"])]));
        outcomes.iter().for_each(|o| world.workers.will("a", o.clone()));
        world.workers.will("test", finished(json!({"verdict": "fail", "feedback": "the build is red"})));
        let mapping = json!({"approved": "ok", "needs_human": "person", "needs_human_question": "why",
            "proposed_change": "change"});
        let run = world.run(json!({"output_mapping": mapping})).await;
        completed(&run);
        assert_eq!((world.workers.ran("a"), world.workers.ran("test")), (outcomes.len(), validated));
        // A workflow that knows nothing about the change asks a person.
        assert_eq!((&run.state["ok"], &run.state["person"]), (&json!(false), &json!(true)));
        let why = run.state["why"].as_str().unwrap();
        assert!(why.contains("ci/build.yml") && why.contains("still uses the old version"), "{why}");
        assert_eq!((&run.state["change"], &result(&run)["proposed_change"]), (&change, &change));
        assert_eq!(result(&run)["blocked_by_repository"], json!(null));
    }
}

/// The workflow asks a person whenever nobody said `pass`.
#[tokio::test]
async fn the_result_explains_itself_when_nobody_asked_anything() {
    for (outcome, expected) in [
        (json!({"verdict": "unclear", "feedback": "I cannot see the logs"}), "verdict unclear: I cannot see the logs"),
        (json!({"verdict": "pass", "summary": "QA: PASS"}), "verdict pass: QA: PASS"),
        (json!({"feedback": ["No test.", "No docs."], "summary": "x"}), "No test.; No docs."),
        (json!({"verdict": "unclear", "files": {"a.env": "KEY=1"}}), "verdict unclear"),
        (json!({"verdict": "n/a", "files": {"a.env": "KEY=1"}}), "finished, with nothing to read here"),
        (json!({"verdict": "ok", "feedback": {"a.env": "KEY=1"}, "result": "{\"a.env\": \"KEY=1\"}"}), "verdict ok"),
        (json!({"summary": "```\nKEY=1\n```", "result": "See this:\n```\nKEY=1\n```"}), "See this:"),
    ] {
        let world = World::new().await;
        world.workers.will("qa", finished(outcome));
        let run = world.run(json!({"plan": [check("qa", &[])], "automation": "bypass"})).await;
        completed(&run);
        let result = result(&run);
        assert_eq!(result.get("needs_human_question"), None);
        let explanation = result["explanation"].as_str().unwrap();
        assert!(explanation.ends_with(&format!("\n- qa (validation): {expected}")), "{explanation}");
    }
}

/// The comment may be public, and an error can have anything in it.
#[tokio::test]
async fn the_explanation_names_an_error_and_does_not_show_it() {
    let world = World::new().await;
    world.model.will(add(&[code("a", &[])]));
    world.model.will(json!({"kind": "fail", "text": "a: spawn /srv/runner-7: token=abc"}));
    world.workers.will("a", failed("spawn /srv/runner-7: token=abc"));
    let run = world.run(json!({"limits": {"max_retries": 0}})).await;
    let result = &run.step_outputs[STEP][STEP];
    assert!(result["error"].as_str().unwrap().contains("runner-7"), "{result}");
    let explanation = result["explanation"].as_str().unwrap();
    assert!(explanation.contains("ended with an error") && explanation.contains("- a (execution): "), "{explanation}");
    assert!(!explanation.contains("runner-7"), "{explanation}");
}

#[tokio::test]
async fn an_unusable_proposal_changes_nothing() {
    for (written, logged) in [(json!("n/a"), false), (json!({"edits": []}), false), (json!({"edits": [1]}), true)] {
        let world = World::new().await;
        world.model.will(add(&[code("a", &[]), check("test", &["a"])]));
        world.model.will(finish());
        world.workers.will("a", finished(json!({"head_sha": "abc1234", "proposed_change": written})));
        world.workers.will("test", finished(json!({"verdict": "pass"})));
        let run = world.run(json!({})).await;
        completed(&run);
        let result = result(&run);
        assert_eq!((&result["proposed_change"], &result["approved"]), (&json!(null), &json!(true)));
        assert_eq!(result.get("needs_human"), None);
        assert_eq!(record(&run).events.iter().any(|e| e.kind == "proposed_change_ignored"), logged);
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

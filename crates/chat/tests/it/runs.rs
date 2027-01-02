//! Runs of a session: in its plan, asking and ending, wherever carrier dies.

use std::time::Duration;

use carrier_chat::{
    Answer, Author, Chat, End, EntryKind, GivenAnswer, ItemAgent, ItemStatus, NewAsk, NoticeLevel, Question, RunJob,
    RunReport, SessionState, Update,
};
use carrier_core::model::RunStatus;
use carrier_core::{json, Error, Value};

use crate::machine::{until, user, Machine, Process};
use crate::support::{begin, op, person, world};

fn report(mark: &str, status: RunStatus) -> RunReport {
    let job = |id: &str, status| RunJob {
        id: id.into(),
        title: format!("Do {id}"),
        agent: ItemAgent { id: "coder".into(), name: "Coder".into() },
        status,
        result: None,
        question: None,
    };
    RunReport {
        mark: mark.into(),
        status,
        jobs: vec![job("a", ItemStatus::InProgress), job("b", ItemStatus::Pending)],
        result: None,
        asks: Vec::new(),
        answers: Vec::new(),
        end: None,
    }
}

fn asking(mark: &str) -> RunReport {
    let questions = vec![Question { question: "Which port?".into(), options: Vec::new() }];
    let kind = EntryKind::Question { questions, answers: None, answered_by: None };
    let asks = vec![NewAsk { request: "r1".into(), about: json!(["d1"]), kind }];
    RunReport { asks, ..report(mark, RunStatus::WaitingApproval) }
}

fn ended(mark: &str) -> RunReport {
    let end = Some((NoticeLevel::Info, "It is done.".into()));
    RunReport { end, result: Some("All good".into()), ..report(mark, RunStatus::Completed) }
}

fn becomes(machine: &Machine, run: &str, report: RunReport) {
    machine.agent().runs.insert(run.into(), report);
}

/// The entries in short.
async fn told(process: &Process, id: &str) -> Vec<String> {
    let entries = process.entries(id).await.into_iter().map(|entry| match entry.kind {
        EntryKind::User { text, .. } => format!("user {text}"),
        EntryKind::Notice { text, .. } => format!("notice {text}"),
        EntryKind::Question { answers, .. } => format!("question {answers:?}"),
        other => format!("{other:?}"),
    });
    entries.collect()
}

async fn view(process: &Process, id: &str) -> Value {
    json!(process.snapshot(id).await)
}

#[tokio::test(start_paused = true)]
async fn each_run_is_an_item_of_the_plan_with_its_jobs_below() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.assistant().await;
    process.chats.add_run(&id, None, "one", "Build", 2).await.unwrap();
    process.chats.add_run(&id, None, "two", "Test", 2).await.unwrap();
    let full = process.chats.add_run(&id, None, "three", "More", 2).await;
    assert!(matches!(full, Err(Error::Conflict(_))), "{full:?}");
    becomes(&machine, "one", report("1", RunStatus::Running));
    becomes(&machine, "two", report("1", RunStatus::Running));
    tokio::time::sleep(Duration::from_secs(5)).await;

    let seen = view(&process, &id).await;
    assert_eq!(seen["session"]["work"][1], json!({ "run_id": "two", "title": "Test", "status": "running" }));
    let items = seen["plan"]["items"].as_array().unwrap();
    let shown: Vec<_> =
        items.iter().map(|i| (i["run_id"].as_str(), i["job_id"].as_str(), i["parent"].as_str())).collect();
    let expected = [
        (Some("one"), None, None),
        (Some("one"), Some("a"), Some("1")),
        (Some("one"), Some("b"), Some("1")),
        (Some("two"), None, None),
        (Some("two"), Some("a"), Some("4")),
        (Some("two"), Some("b"), Some("4")),
    ];
    assert_eq!(shown, expected);
    assert_eq!(items[1]["agent"], json!({ "id": "coder", "name": "Coder" }));
    // What is being worked on, whoever does it.
    assert_eq!(seen["session"]["plan_summary"]["current"]["title"], "Do a");
    let revision = seen["plan"]["rev"].clone();
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(view(&process, &id).await["plan"]["rev"], revision, "nothing changed");

    process.chats.forget_run(&id, "two").await.unwrap();
    becomes(&machine, "one", ended("2"));
    tokio::time::sleep(Duration::from_secs(5)).await;
    let seen = view(&process, &id).await;
    assert_eq!(
        (&seen["plan"]["items"][0]["status"], &seen["plan"]["items"][0]["result"]),
        (&json!("done"), &json!("All good"))
    );
    assert_eq!(seen["session"]["work"].as_array().unwrap().len(), 1);
}

/// The person goes on writing while a run asks, and answers it when they like.
#[tokio::test(start_paused = true)]
async fn a_question_of_a_run_outlives_the_turns_and_is_answered_once() {
    let (world, machine, anna) = (world(), Machine::default(), user("anna"));
    let process = Process::start(&world, &machine);
    let id = process.assistant().await;
    process.chats.add_run(&id, None, "one", "Build", 2).await.unwrap();
    becomes(&machine, "one", asking("1"));
    process.reaches(&id, SessionState::NeedsYou).await;
    process.send(&id, "hello", false).await;
    until(&machine, "prompt", |agent| agent.prompts == ["hello"]).await;
    machine.says(Update::Ended(End::Done));
    until(&machine, "the end", |agent| agent.slots == 0).await;
    process.reaches(&id, SessionState::NeedsYou).await;
    assert_eq!(told(&process, &id).await, ["question None", "user hello"]);

    let question = process.entries(&id).await.remove(0);
    let answer = |texts: &[&str]| Answer::Question { answers: texts.iter().map(|text| (*text).into()).collect() };
    let two = process.chats.answer(&anna, &id, &op("two"), &question.id, answer(&["80", "81"])).await;
    assert!(matches!(two, Err(Error::Invalid(_))), "{two:?}");
    assert!(machine.agent().run_answers.is_empty());
    for name in ["a", "a", "b"] {
        process.chats.answer(&anna, &id, &op(name), &question.id, answer(&["80"])).await.unwrap();
    }
    assert_eq!(machine.agent().run_answers, [("one".into(), "r1".into(), answer(&["80"]))]);
    becomes(&machine, "one", report("2", RunStatus::Running));
    process.reaches(&id, SessionState::Idle).await;
    assert_eq!(view(&process, &id).await["session"]["open_entries"], json!([]));
}

#[tokio::test(start_paused = true)]
async fn an_answer_from_elsewhere_or_none_at_all_settles_the_question() {
    for (is_answered, kept) in [(true, "question Some([\"80\"])"), (false, "question Some([])")] {
        let (world, machine) = (world(), Machine::default());
        let process = Process::start(&world, &machine);
        let id = process.assistant().await;
        process.chats.add_run(&id, None, "one", "Build", 2).await.unwrap();
        becomes(&machine, "one", asking("1"));
        process.reaches(&id, SessionState::NeedsYou).await;
        let entry = process.entries(&id).await.remove(0).id;
        let given = GivenAnswer { entry, answer: Answer::Question { answers: vec!["80".into()] }, by: person("bob") };
        let answers = if is_answered { vec![given] } else { Vec::new() };
        becomes(&machine, "one", RunReport { answers, ..report("2", RunStatus::Running) });
        process.reaches(&id, SessionState::Idle).await;
        assert_eq!(told(&process, &id).await, [kept]);
    }
}

/// The end of a run waits for the answer that is being given, and for the one
/// the assistant itself waits for.
#[tokio::test(start_paused = true)]
async fn the_end_of_a_run_disturbs_no_turn() {
    let (world, machine, anna) = (world(), Machine::default(), user("anna"));
    let process = Process::start(&world, &machine);
    let id = process.assistant().await;
    process.chats.add_run(&id, None, "one", "Build", 2).await.unwrap();
    process.send(&id, "hello", false).await;
    until(&machine, "prompt", |agent| agent.prompts == ["hello"]).await;
    let questions = vec![Question { question: "Which one?".into(), options: Vec::new() }];
    machine.says(Update::Question { request: json!("q1"), questions });
    process.reaches(&id, SessionState::NeedsYou).await;
    becomes(&machine, "one", ended("1"));
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(told(&process, &id).await, ["user hello", "question None", "notice It is done."]);
    assert_eq!(machine.agent().prompts.len(), 1);

    let question = process.entries(&id).await.remove(1).id;
    let answer = Answer::Question { answers: vec!["this".into()] };
    process.chats.answer(&anna, &id, &op("a"), &question, answer).await.unwrap();
    until(&machine, "answer", |agent| agent.answers == [(json!("q1"), Some("this".into()))]).await;
    machine.says(Update::Ended(End::Done));
    until(&machine, "the result", |agent| agent.prompts == ["hello", "It is done."]).await;
}

#[tokio::test(start_paused = true)]
async fn a_run_asks_and_ends_once_wherever_carrier_dies() {
    for writes in 0..14 {
        for is_asking in [true, false] {
            let (world, machine) = (world(), Machine::default());
            machine.agent().known = Some(Vec::new());
            let first = Process::start(&world, &machine);
            let id = first.assistant().await;
            first.chats.add_run(&id, None, "one", "Build", 2).await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
            becomes(&machine, "one", if is_asking { asking("1") } else { ended("1") });
            world.traffic.die_after(writes, writes % 2 == 0);
            tokio::time::sleep(Duration::from_secs(2)).await;
            first.stop().await;
            world.traffic.revive();

            let second = Process::start(&world, &machine);
            tokio::time::sleep(Duration::from_secs(30)).await;
            let case = format!("died at write {writes}, is_asking: {is_asking}");
            if is_asking {
                assert_eq!(told(&second, &id).await, ["question None"], "{case}");
                second.reaches(&id, SessionState::NeedsYou).await;
            } else {
                assert_eq!(told(&second, &id).await, ["notice It is done."], "{case}");
                assert_eq!(machine.agent().prompts, ["It is done."], "{case}");
                machine.says(Update::Ended(End::Done));
                second.reaches(&id, SessionState::Idle).await;
            }
            second.stop().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_closed_session_hears_nothing_of_its_runs() {
    let (world, machine, anna) = (world(), Machine::default(), user("anna"));
    let process = Process::start(&world, &machine);
    let id = process.assistant().await;
    process.chats.add_run(&id, None, "one", "Build", 2).await.unwrap();
    becomes(&machine, "one", asking("1"));
    process.reaches(&id, SessionState::NeedsYou).await;
    process.chats.close(&anna, &id).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    // Nobody looks at it any more, however long it waits for a person.
    let looks = machine.agent().looks;
    becomes(&machine, "one", ended("2"));
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(machine.agent().looks, looks);
    assert_eq!(told(&process, &id).await, ["question Some([])"]);
    let seen = view(&process, &id).await;
    assert_eq!(
        (&seen["session"]["work"][0]["status"], &seen["session"]["state"]),
        (&json!("waiting_approval"), &json!("closed"))
    );
    assert!(machine.agent().prompts.is_empty());
}

/// It waits for a person, and its question is not there yet.
#[tokio::test(start_paused = true)]
async fn a_run_that_is_reported_again_and_again_holds_up_nothing() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.assistant().await;
    process.chats.add_run(&id, None, "one", "Build", 2).await.unwrap();
    becomes(&machine, "one", report("", RunStatus::WaitingApproval));
    process.send(&id, "hello", false).await;
    until(&machine, "prompt", |agent| agent.prompts == ["hello"]).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    let looks = machine.agent().looks;
    assert!((30..=70).contains(&looks), "{looks} in a minute");
}

/// Decisions can go missing from a run, or change.
#[tokio::test(start_paused = true)]
async fn an_answer_that_does_not_fit_the_question_does_not_end_the_following() {
    let two = Answer::Question { answers: vec!["80".into(), "81".into()] };
    for answer in [two, Answer::Permission { answer: "approve".into() }] {
        let (world, machine) = (world(), Machine::default());
        let process = Process::start(&world, &machine);
        let id = process.assistant().await;
        process.chats.add_run(&id, None, "one", "Build", 2).await.unwrap();
        becomes(&machine, "one", asking("1"));
        process.reaches(&id, SessionState::NeedsYou).await;
        let entry = process.entries(&id).await.remove(0).id;
        let answers = vec![GivenAnswer { entry, answer, by: person("bob") }];
        becomes(&machine, "one", RunReport { answers, ..ended("2") });
        until(&machine, "the result", |agent| agent.prompts == ["It is done."]).await;
        assert_eq!(told(&process, &id).await, ["question Some([])", "notice It is done."]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_result_is_told_while_messages_wait_for_the_end_of_a_cap() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.assistant().await;
    process.chats.add_run(&id, None, "one", "Build", 2).await.unwrap();
    machine.agent().is_capped = true;
    process.send(&id, "hello", false).await;
    process.reaches(&id, SessionState::OutOfQuota).await;
    becomes(&machine, "one", ended("1"));
    until(&machine, "the result", |agent| agent.prompts == ["It is done."]).await;
    machine.says(Update::Ended(End::Done));
    process.reaches(&id, SessionState::OutOfQuota).await;
    assert_eq!(machine.agent().prompts.len(), 1);

    machine.agent().is_capped = false;
    process.send(&id, "again", false).await;
    until(&machine, "the message", |agent| agent.prompts == ["It is done.", "hello"]).await;
}

#[tokio::test(start_paused = true)]
async fn what_the_assistant_does_itself_is_found_beside_its_runs() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.assistant().await;
    process.chats.add_run(&id, None, "one", "Build", 2).await.unwrap();
    becomes(&machine, "one", report("1", RunStatus::Running));
    until(&machine, "a look", |agent| agent.looks > 1).await;
    let chat = Chat::open(world.stores.clone(), &id).await.unwrap();
    chat.update_plan(&[begin("Read")], Author::Agent).await.unwrap();

    process.send(&id, "hello", false).await;
    until(&machine, "prompt", |agent| agent.prompts == ["hello"]).await;
    let questions = vec![Question { question: "Which one?".into(), options: Vec::new() }];
    machine.says(Update::Question { request: json!("q1"), questions });
    process.reaches(&id, SessionState::NeedsYou).await;
    let question = process.entries(&id).await.remove(1);
    assert_eq!(question.plan_item.as_deref(), Some("4"));
    let item = view(&process, &id).await["plan"]["items"][3].clone();
    assert_eq!((&item["status"], &item["question"]), (&json!("needs_human"), &json!("Which one?")));
}

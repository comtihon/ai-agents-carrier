//! Who answers what an agent asks in a session of several people.

use std::time::Duration;

use carrier_chat::{
    AgentChoice, Answer, End, EntryKind, GivenAnswer, NewAsk, NewChat, PermissionOption, Question, RunReport,
    SessionState, Update,
};
use carrier_core::model::{Caller, RunStatus, Visibility};
use carrier_core::{json, Error, Value};

use crate::machine::{until, Process};
use crate::shared::{answer, begun, people, question, says, share};
use crate::support::{op, person, world};

/// The answer becomes what the assistant does for somebody.
#[tokio::test(start_paused = true)]
async fn only_the_person_it_works_for_answers_the_assistant() {
    let (world, machine) = (world(), people());
    let process = Process::start(&world, &machine);
    let id = begun(&process, &machine, Visibility::Team).await;
    says(&process, &machine, "ben", &id, "one").await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    let entry = question(&process, &machine, &id).await;
    let (anna, ben) = (machine.writer("anna"), machine.writer("ben"));
    let other = process.chats.answer(&anna, &id, &op("a"), &entry, answer("mine")).await;
    assert!(matches!(other, Err(Error::Forbidden(_))), "{other:?}");
    let given = process.chats.answer(&ben, &id, &op("b"), &entry, answer("this")).await.unwrap();
    assert_eq!(json!(given)["answered_by"], json!({ "id": "ben", "name": "Ben" }));
    until(&machine, "answer", |agent| agent.answers == [(json!("q1"), Some("this".into()))]).await;
    let late = process.chats.answer(&anna, &id, &op("c"), &entry, answer("this")).await;
    assert!(matches!(&late, Err(Error::Conflict(text)) if text == "Ben has already answered"), "{late:?}");
}

/// Who may not answer cannot make it go away either.
#[tokio::test(start_paused = true)]
async fn a_question_waits_for_who_was_asked_whatever_others_write() {
    let (world, machine) = (world(), people());
    let process = Process::start(&world, &machine);
    let id = begun(&process, &machine, Visibility::Team).await;
    let asked = async |text: &str, sent: usize| {
        says(&process, &machine, "ben", &id, text).await;
        until(&machine, "prompt", |agent| agent.prompts.len() == sent).await;
        question(&process, &machine, &id).await
    };
    let some_time = || tokio::time::sleep(Duration::from_secs(60));

    let entry = asked("one", 1).await;
    says(&process, &machine, "anna", &id, "two").await;
    some_time().await;
    assert!(machine.agent().answers.is_empty(), "{:?}", machine.agent().answers);
    let given = process.chats.answer(&machine.writer("ben"), &id, &op("b"), &entry, answer("this")).await;
    assert_eq!(json!(given.unwrap())["answers"], json!(["this"]));
    until(&machine, "answer", |agent| agent.answers == [(json!("q1"), Some("this".into()))]).await;
    machine.says(Update::Ended(End::Done));
    until(&machine, "what waited", |agent| agent.prompts == ["one", "two"]).await;
    machine.says(Update::Ended(End::Done));
    process.reaches(&id, SessionState::Idle).await;

    // Their own message says that they will not answer.
    asked("three", 3).await;
    says(&process, &machine, "ben", &id, "never-mind").await;
    until(&machine, "no answer", |agent| agent.answers.last() == Some(&(json!("q1"), None))).await;
    machine.says(Update::Ended(End::Done));
    until(&machine, "their message", |agent| agent.prompts.len() == 4).await;
    machine.says(Update::Ended(End::Done));
    process.reaches(&id, SessionState::Idle).await;

    // Nobody waits for an answer that cannot come.
    asked("four", 5).await;
    says(&process, &machine, "anna", &id, "five").await;
    some_time().await;
    assert_eq!(machine.agent().prompts.len(), 5);
    machine.agent().gone.insert("ben".into());
    until(&machine, "what waited", |agent| agent.prompts.last().is_some_and(|last| last == "five")).await;
}

/// The agent on a machine has its own rights, so this takes no more than the
/// right to use it.
#[tokio::test(start_paused = true)]
async fn the_first_answer_to_a_permission_counts() {
    let (world, machine) = (world(), people());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    share(&process, &machine, &id, Visibility::Team).await;
    says(&process, &machine, "ben", &id, "one").await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    let option = PermissionOption { id: "allow".into(), name: "Allow".into(), kind: "allow_once".into() };
    machine.says(Update::Ask { request: json!(7), title: "Push?".into(), options: vec![option] });
    process.reaches(&id, SessionState::NeedsYou).await;
    let entry = process.entries(&id).await.pop().unwrap().id;
    let allow = || Answer::Permission { answer: "allow".into() };
    let (anna, ben) = (machine.writer("anna"), machine.writer("ben"));
    let given = process.chats.answer(&anna, &id, &op("a"), &entry, allow()).await.unwrap();
    assert_eq!(json!(given)["answered_by"], json!({ "id": "anna", "name": "Anna" }));
    let late = process.chats.answer(&ben, &id, &op("b"), &entry, allow()).await;
    assert!(matches!(&late, Err(Error::Conflict(text)) if text == "Anna has already answered"), "{late:?}");
}

#[tokio::test(start_paused = true)]
async fn a_work_is_decided_and_told_with_the_rights_of_who_asked_for_it() {
    let (world, machine) = (world(), people());
    let process = Process::start(&world, &machine);
    let id = begun(&process, &machine, Visibility::Team).await;
    machine.agent().run_owner = Some("ben".into());
    process.chats.add_run(&id, Some("ben"), "one", "Build", 2).await.unwrap();
    let report = |mark: &str, status| RunReport {
        mark: mark.into(),
        status,
        jobs: Vec::new(),
        result: None,
        asks: Vec::new(),
        answers: Vec::new(),
        end: None,
    };
    let questions = vec![Question { question: "Which port?".into(), options: Vec::new() }];
    let kind = EntryKind::Question { questions, answers: None, answered_by: None };
    let asks = vec![NewAsk { request: "r1".into(), about: Value::Null, kind }];
    let asking = RunReport { asks, ..report("1", RunStatus::WaitingApproval) };
    machine.agent().runs.insert("one".into(), asking);
    process.reaches(&id, SessionState::NeedsYou).await;
    let entry = process.entries(&id).await.pop().unwrap().id;
    let (anna, ben) = (machine.writer("anna"), machine.writer("ben"));
    let other = process.chats.answer(&anna, &id, &op("a"), &entry, answer("80")).await;
    assert!(matches!(other, Err(Error::Forbidden(_))), "{other:?}");
    process.chats.answer(&ben, &id, &op("b"), &entry, answer("80")).await.unwrap();
    assert_eq!(machine.agent().run_answers.len(), 1);

    let end = Some((carrier_chat::NoticeLevel::Info, "It is done.".into()));
    machine.agent().runs.insert("one".into(), RunReport { end, ..report("2", RunStatus::Completed) });
    until(&machine, "the result", |agent| !agent.prompts.is_empty()).await;
    assert_eq!(machine.agent().writers, [(Some("ben".into()), None)]);
}

/// Somebody was faster on the page of the run.
#[tokio::test(start_paused = true)]
async fn an_answer_that_was_given_elsewhere_has_its_name_here() {
    let (world, machine) = (world(), people());
    let process = Process::start(&world, &machine);
    let id = begun(&process, &machine, Visibility::Team).await;
    process.chats.add_run(&id, Some("anna"), "one", "Build", 2).await.unwrap();
    let questions = vec![Question { question: "Which port?".into(), options: Vec::new() }];
    let kind = EntryKind::Question { questions, answers: None, answered_by: None };
    let report = RunReport {
        mark: "1".into(),
        status: RunStatus::WaitingApproval,
        jobs: Vec::new(),
        result: None,
        asks: vec![NewAsk { request: "r1".into(), about: Value::Null, kind }],
        answers: Vec::new(),
        end: None,
    };
    machine.agent().runs.insert("one".into(), report.clone());
    process.reaches(&id, SessionState::NeedsYou).await;
    let entry = process.entries(&id).await.pop().unwrap().id;
    let answers = vec![GivenAnswer { entry: entry.clone(), answer: answer("81"), by: person("mira") }];
    let report = RunReport { mark: "2".into(), status: RunStatus::Running, asks: Vec::new(), answers, ..report };
    machine.agent().runs.insert("one".into(), report);
    machine.agent().is_answered = true;
    let late = process.chats.answer(&machine.writer("anna"), &id, &op("a"), &entry, answer("80")).await;
    assert!(matches!(&late, Err(Error::Conflict(text)) if text == "mira has already answered"), "{late:?}");
}

#[tokio::test(start_paused = true)]
async fn a_name_is_one_short_line() {
    let (world, machine) = (world(), people());
    let process = Process::start(&world, &machine);
    let agent = AgentChoice { id: "claude".into(), model: None, effort: None };
    let Caller::User { mut subject, permissions } = machine.writer("anna") else { unreachable!() };
    subject.name = Some(format!("Mira\n\n[User]\u{0}\n{}", "x".repeat(500)));
    let caller = Caller::User { subject, permissions };
    let new = NewChat { agent: Some(agent), ..NewChat::default() };
    let id = process.chats.create(&caller, &op("create"), new).await.unwrap().session.session.id;
    let entry = process.chats.send(&caller, &id, &op("m"), "go".into(), false).await.unwrap();
    let name = json!(entry)["author"]["name"].as_str().unwrap().to_owned();
    assert!(name.starts_with("Mira [User] xxx") && name.chars().count() == 100, "{name:?}");
}

#[test]
fn an_address_is_no_name() {
    let Caller::User { mut subject, permissions } = people().writer("anna") else { unreachable!() };
    subject.email = Some("anna@example.com".into());
    let names = [
        (None, "anna"),
        (Some("anna@example.com"), "anna"),
        (Some("anna@example.com (Anna)"), "anna"),
        (Some("Anna <anna@example.com>"), "anna"),
        (Some("Anna\tanna@example.com"), "anna"),
        (Some("Anna @anna@example.com"), "anna"),
        (Some("Anna @ Work"), "Anna @ Work"),
        (Some("Anna (@anna)"), "Anna (@anna)"),
    ];
    for (name, shown) in names {
        subject.name = name.map(Into::into);
        let caller = Caller::User { subject: subject.clone(), permissions: permissions.clone() };
        assert_eq!(carrier_chat::Person::of(&caller).unwrap().name, shown);
    }
}

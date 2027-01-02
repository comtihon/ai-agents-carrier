//! What a session has of its own when it names no agent, and what its backend
//! may do that a machine does not.

use std::time::Duration;

use carrier_chat::{
    AgentChoice, Answer, End, EntryKind, Event, NewChat, Question, SessionChange, SessionState, Update,
};
use carrier_core::model::Visibility;
use carrier_core::{json, Error, Value};

use crate::machine::{until, user, Machine, Process, SECRET};
use crate::support::{op, world, World};

fn asks() -> Update {
    let question = |text: &str| Question { question: text.into(), options: vec!["a".into(), "b".into()] };
    Update::Question { request: json!("q1"), questions: vec![question("Which one?"), question("Since when?")] }
}

fn answers(given: &[&str]) -> Answer {
    Answer::Question { answers: given.iter().map(|&text| text.into()).collect() }
}

async fn is_followed(world: &World, id: &str) -> bool {
    json!(world.stores.sessions.get(id).await.unwrap().unwrap())["has_work"] == true
}

#[tokio::test(start_paused = true)]
async fn the_first_message_gives_the_title() {
    let (world, elsewhere, machine) = (world(), world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.assistant().await;
    let empty = json!(process.snapshot(&id).await.session);
    assert_eq!((&empty["title"], &empty["assistant"], &empty["agent"]), (&json!(""), &json!(true), &Value::Null));
    assert_eq!((&empty["visibility"], &empty["work"]), (&json!("private"), &json!([])));
    assert!(process.chats.list(&user("anna")).await.unwrap().is_empty(), "nobody wrote anything in it");

    let long = format!("\n  {}\nmore", "é".repeat(81));
    process.chats.send(&user("anna"), &id, &op("long"), long, false).await.unwrap();
    process.send(&id, "second", false).await;
    assert_eq!(process.chats.list(&user("anna")).await.unwrap().len(), 1);
    assert_eq!(process.snapshot(&id).await.session.session.title, format!("{}…", "é".repeat(80)));

    let process = Process::start(&elsewhere, &machine);
    let on_machine = json!(process.snapshot(&process.session().await).await.session);
    assert_eq!((&on_machine["assistant"], &on_machine["agent"]["id"]), (&json!(false), &json!("claude")));
}

#[tokio::test]
async fn a_session_cannot_be_shared_yet() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    for (visibility, is_accepted) in
        [(Visibility::Team, false), (Visibility::Public, false), (Visibility::Private, true)]
    {
        let new = NewChat { visibility: Some(visibility), ..NewChat::default() };
        let made = process.chats.create(&user("anna"), &op("create"), new).await;
        assert!(if is_accepted { made.is_ok() } else { matches!(made, Err(Error::Invalid(_))) }, "{visibility:?}");
    }
}

/// The answer may take days, and nobody has to hold the session so long.
#[tokio::test(start_paused = true)]
async fn nobody_follows_a_session_that_waits_for_a_person() {
    let (world, machine) = (world(), Machine::default());
    let first = Process::start(&world, &machine);
    let id = first.assistant().await;
    first.send(&id, "deploy", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    machine.says(asks());
    first.reaches(&id, SessionState::NeedsYou).await;
    until(&machine, "slot given back", |agent| agent.slots == 0).await;
    assert!(!is_followed(&world, &id).await);
    first.stop().await;

    let second = Process::start(&world, &machine);
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(machine.agent().resumed, 0);
    let question = second.entries(&id).await.pop().unwrap();
    let anna = user("anna");
    let short = second.chats.answer(&anna, &id, &op("short"), &question.id, answers(&["a"])).await;
    assert!(matches!(short, Err(Error::Invalid(_))), "{short:?}");
    second.chats.answer(&anna, &id, &op("yes"), &question.id, answers(&["a", "today"])).await.unwrap();
    until(&machine, "answer", |agent| agent.answers == [(json!("q1"), Some("a, today".into()))]).await;
    machine.writes("Done.");
    machine.says(Update::Ended(End::Done));
    second.reaches(&id, SessionState::Idle).await;
    assert_eq!(machine.agent().prompts.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_answer_is_kept_and_passed_on_as_the_backend_wants_it_written() {
    let (world, machine, anna) = (world(), Machine::default(), user("anna"));
    let process = Process::start(&world, &machine);
    let id = process.assistant().await;
    process.send(&id, "deploy", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    machine.says(asks());
    process.reaches(&id, SessionState::NeedsYou).await;
    let question = process.entries(&id).await.pop().unwrap();
    let typed = || answers(&["a", SECRET]);
    // With `b` from a client that never heard of the first one.
    for name in ["a", "a", "b"] {
        let entry = process.chats.answer(&anna, &id, &op(name), &question.id, typed()).await.unwrap();
        let EntryKind::Question { answers: Some(given), .. } = entry.kind else { panic!("{entry:?}") };
        assert_eq!(given, ["a", "****"]);
    }
    until(&machine, "answer", |agent| agent.answers == [(json!("q1"), Some("a, ****".into()))]).await;
    let other = process.chats.answer(&anna, &id, &op("c"), &question.id, answers(&["a", "b"])).await;
    assert!(matches!(other, Err(Error::Conflict(_))), "{other:?}");
}

#[tokio::test(start_paused = true)]
async fn what_a_session_is_about_is_written_as_the_backend_wants_it() {
    let (machine, anna) = (Machine::default(), user("anna"));
    let claude = AgentChoice { id: "claude".into(), model: None, effort: None };
    for (agent, kept) in [(None, "****"), (Some(claude), SECRET)] {
        let world = world();
        let process = Process::start(&world, &machine);
        let text = || SECRET.to_owned();
        let new = NewChat { title: text(), goal: text(), project: Some(text()), agent, visibility: None };
        let made = process.chats.create(&anna, &op("create"), new).await.unwrap();
        let session = &made.session.session;
        let shown = (session.title.as_str(), made.plan.goal.as_str(), session.project.as_deref());
        assert_eq!(shown, (kept, kept, Some(kept)));
        let change = SessionChange { title: Some(format!("no {SECRET}")), model: None };
        let renamed = process.chats.change(&anna, &session.id, change).await.unwrap();
        assert_eq!(renamed.session.title, format!("no {kept}"));
    }
}

#[tokio::test(start_paused = true)]
async fn another_message_or_an_interrupt_calls_a_question_off() {
    for is_interrupt in [false, true] {
        let (world, machine) = (world(), Machine::default());
        let process = Process::start(&world, &machine);
        let id = process.assistant().await;
        process.send(&id, "deploy", false).await;
        until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
        machine.says(asks());
        process.reaches(&id, SessionState::NeedsYou).await;
        if is_interrupt {
            process.chats.interrupt(&user("anna"), &id, &op("stop")).await.unwrap();
        } else {
            process.send(&id, "forget-it", false).await;
        }
        until(&machine, "called off", |agent| agent.answers == [(json!("q1"), None)]).await;
        machine.says(Update::Ended(End::Done));
        if is_interrupt {
            process.reaches(&id, SessionState::Idle).await;
        } else {
            until(&machine, "next prompt", |agent| agent.prompts == ["deploy", "forget-it"]).await;
        }
        let question = process.entries(&id).await.remove(1);
        assert!(matches!(&question.kind, EntryKind::Question { answers: Some(given), .. } if given.is_empty()));
        let late = process.chats.answer(&user("anna"), &id, &op("late"), &question.id, answers(&["a", "b"])).await;
        assert!(matches!(late, Err(Error::Conflict(_))), "{late:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_draft_is_told_live_and_named_by_the_session() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.assistant().await;
    let cursor = process.snapshot(&id).await.cursor;
    let mut watch = process.chats.watch(&user("anna"), &id, cursor).await.unwrap();
    process.send(&id, "draft", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    for (workflow, revision) in [("one", 1), ("two", 1), ("one", 2)] {
        let data = json!({"workflow_id": workflow, "revision": revision});
        machine.says(Update::Draft { workflow_id: workflow.into(), data });
    }
    machine.says(Update::Ended(End::Done));
    process.reaches(&id, SessionState::Idle).await;
    assert_eq!(process.snapshot(&id).await.session.session.drafts, ["two", "one"]);
    let mut told = Vec::new();
    while told.len() < 3 {
        for change in watch.next().await.unwrap().iter() {
            if let Event::Draft(data) = &*change.1 {
                told.push((data["workflow_id"].clone(), data["revision"].clone()));
            }
        }
    }
    assert_eq!(told, [(json!("one"), json!(1)), (json!("two"), json!(1)), (json!("one"), json!(2))]);
}

/// One that knows its messages gets it again, and does the work once.
#[tokio::test(start_paused = true)]
async fn a_message_reaches_an_agent_that_knows_it_wherever_carrier_dies() {
    for writes in 0..12 {
        let (world, machine) = (world(), Machine::default());
        machine.agent().known = Some(Vec::new());
        let first = Process::start(&world, &machine);
        let id = first.assistant().await;
        first.send(&id, "build", false).await;
        world.traffic.die_after(writes, writes % 2 == 0);
        tokio::time::sleep(Duration::from_secs(1)).await;
        first.stop().await;
        world.traffic.revive();

        let second = Process::start(&world, &machine);
        until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(machine.agent().prompts, ["build"], "died at write {writes}");
        machine.says(Update::Ended(End::Done));
        second.reaches(&id, SessionState::Idle).await;
        second.stop().await;
    }
}

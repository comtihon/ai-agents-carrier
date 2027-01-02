//! Sessions followed from the message to the end of the turn, across restarts.

use std::time::Duration;

use carrier_chat::{
    Answer, Delivery, End, Entry, EntryKind, Event, PermissionOption, SessionState, StoredSession, ToolStatus,
    ToolUpdate, Update,
};
use carrier_core::{json, Error, Value};
use chrono::{TimeDelta, Utc};

use crate::machine::{until, user, Agent, Machine, Process, FRAMES};
use crate::support::{op, world, World};

fn ask() -> Update {
    let option = |id: &str| PermissionOption { id: id.into(), name: id.into(), kind: format!("{id}_once") };
    Update::Ask { request: json!(7), title: "rm -r build".into(), options: vec![option("allow"), option("reject")] }
}

fn tool(status: ToolStatus) -> Update {
    let change = ToolUpdate { title: Some("make".into()), status: Some(status), ..ToolUpdate::default() };
    Update::Tool { call: "call.$1".into(), change }
}

async fn stored(world: &World, id: &str) -> Value {
    json!(world.stores.sessions.get(id).await.unwrap().unwrap())
}

async fn is_followed(world: &World, id: &str) -> bool {
    stored(world, id).await["has_work"] == true
}

/// Where its agent is, for the list of directories that must stay.
async fn place(world: &World, id: &str) -> Option<Value> {
    world.stores.sessions.get(id).await.unwrap().unwrap().place().cloned()
}

/// The clock of stored times is not that of the tests.
async fn interrupted_an_hour_ago(world: &World, id: &str) {
    let mut session = stored(world, id).await;
    session["work"]["turn"]["interrupted"] = json!(Utc::now() - TimeDelta::hours(1));
    world.stores.sessions.put(&serde_json::from_value::<StoredSession>(session).unwrap()).await.unwrap();
}

/// The transcript in short.
fn told(entries: &[Entry]) -> Vec<String> {
    let tell = |entry: &Entry| match &entry.kind {
        EntryKind::User { text, delivery, .. } => format!("user {text} {delivery:?}"),
        EntryKind::Agent { text, is_open } => format!("agent {text}{}", if *is_open { "…" } else { "" }),
        EntryKind::Tool(tool) => format!("tool {} {:?}", tool.title, tool.status),
        EntryKind::Permission { answer, answered_by, .. } => format!("asks {answer:?} {answered_by:?}"),
        EntryKind::Notice { level, .. } => format!("notice {level:?}"),
        other => format!("{other:?}"),
    };
    entries.iter().map(tell).collect()
}

#[tokio::test(start_paused = true)]
async fn a_turn_is_told_in_order_and_gives_its_slot_back() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    process.send(&id, "build", false).await;
    until(&machine, "prompt", |agent| agent.prompts == ["build"] && agent.slots == 1).await;
    machine.writes("I ");
    machine.writes("build.");
    machine.says(tool(ToolStatus::InProgress));
    machine.says(tool(ToolStatus::Completed));
    machine.writes("Done.");
    machine.says(Update::Ended(End::Done));
    process.reaches(&id, SessionState::Idle).await;
    let expected = ["user build Sent", "agent I build.", "tool make Completed", "agent Done."];
    assert_eq!(told(&process.entries(&id).await), expected);
    until(&machine, "slot given back", |agent| agent.slots == 0).await;

    process.send(&id, "again", false).await;
    until(&machine, "second prompt", |agent| agent.prompts.len() == 2).await;
    assert_eq!(machine.agent().opened.len(), 1, "the agent is still there");
}

/// Frames that say nothing lie between the updates of a batch.
#[tokio::test(start_paused = true)]
async fn a_batch_may_jump_over_quiet_frames() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    process.send(&id, "build", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    for text in ["one", " two", " three"] {
        machine.writes(text);
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(told(&process.entries(&id).await), ["user build Sent", "agent one two three…"]);
    assert_eq!(stored(&world, &id).await["connection"]["last_frame"], 3 * FRAMES);
}

/// Nobody follows the session, and still the cursor of a snapshot has to be
/// good for a reader that connects a moment later.
#[tokio::test(start_paused = true)]
async fn a_quiet_session_stays_open_for_its_reader() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    let cursor = process.snapshot(&id).await.cursor;
    tokio::time::sleep(Duration::from_secs(30)).await;
    let mut watch = process.chats.watch(&user("anna"), &id, cursor).await.unwrap();
    process.send(&id, "build", false).await;
    let changes = watch.next().await.unwrap();
    assert!(matches!(&*changes[0].1, Event::Entry(entry) if entry.pos == 1), "{changes:?}");
}

#[tokio::test(start_paused = true)]
async fn a_restart_within_a_turn_loses_and_repeats_nothing() {
    let (world, machine) = (world(), Machine::default());
    let first = Process::start(&world, &machine);
    let id = first.session().await;
    first.send(&id, "build", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    machine.says(tool(ToolStatus::InProgress));
    machine.writes("one ");
    tokio::time::sleep(Duration::from_secs(1)).await;
    // Said, but not stored when the process ends.
    machine.writes("two ");
    first.stop().await;
    machine.writes("three");
    machine.says(tool(ToolStatus::Completed));

    let second = Process::start(&world, &machine);
    until(&machine, "resume", |agent| agent.resumed == 1).await;
    machine.says(Update::Ended(End::Done));
    second.reaches(&id, SessionState::Idle).await;
    let expected = ["user build Sent", "tool make Completed", "agent one two three"];
    assert_eq!(told(&second.entries(&id).await), expected);
    assert_eq!(machine.agent().prompts.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_interrupt_calls_open_questions_off() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    process.send(&id, "clean", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    machine.says(tool(ToolStatus::InProgress));
    machine.says(ask());
    process.reaches(&id, SessionState::NeedsYou).await;
    process.chats.interrupt(&user("anna"), &id, &op("stop")).await.unwrap();
    until(&machine, "interrupt", |agent| agent.interrupts == 1).await;
    assert_eq!(machine.agent().answers, [(json!(7), None)]);
    machine.says(Update::Ended(End::Cancelled));
    process.reaches(&id, SessionState::Idle).await;
    let expected = ["user clean Sent", "tool make Failed", "asks Some(\"cancelled\") None", "notice Info"];
    assert_eq!(told(&process.entries(&id).await), expected);
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_does_not_stop_is_ended() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    process.send(&id, "loop", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    process.chats.interrupt(&user("anna"), &id, &op("stop")).await.unwrap();
    process.reaches(&id, SessionState::Idle).await;
    assert!(machine.agent().connections[0].is_none());
    assert_eq!(told(&process.entries(&id).await), ["user loop Sent", "notice Warning"]);
}

#[tokio::test(start_paused = true)]
async fn a_question_can_be_answered_after_a_restart() {
    let (world, machine) = (world(), Machine::default());
    let first = Process::start(&world, &machine);
    let id = first.session().await;
    first.send(&id, "clean", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    machine.says(ask());
    first.reaches(&id, SessionState::NeedsYou).await;
    first.stop().await;

    let second = Process::start(&world, &machine);
    let question = second.entries(&id).await.pop().unwrap();
    let allow = Answer::Permission { answer: "allow".into() };
    for _ in 0..2 {
        let anna = user("anna");
        second.chats.answer(&anna, &id, &op("yes"), &question.id, allow.clone()).await.unwrap();
    }
    until(&machine, "answer", |agent| !agent.answers.is_empty()).await;
    machine.says(Update::Ended(End::Done));
    second.reaches(&id, SessionState::Idle).await;
    assert_eq!(machine.agent().answers, [(json!(7), Some("allow".into()))]);

    second.chats.close(&user("anna"), &id).await.unwrap();
    let repeated = second.chats.answer(&user("anna"), &id, &op("yes"), &question.id, allow.clone()).await;
    assert_eq!(repeated.unwrap().id, question.id);
    let new = second.chats.answer(&user("anna"), &id, &op("again"), &question.id, allow).await;
    assert!(matches!(new, Err(Error::Conflict(_))), "{new:?}");
}

#[tokio::test(start_paused = true)]
async fn one_of_two_processes_follows_and_the_other_takes_over() {
    let (world, machine) = (world(), Machine::default());
    let first = Process::start(&world, &machine);
    let second = Process::start(&world, &machine);
    let id = first.session().await;
    first.send(&id, "build", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    let started = |agent: &Agent| (agent.opened.len(), agent.resumed);
    assert_eq!(started(&machine.agent()), (1, 0), "only one of them has the agent");

    // Either may have it; a request reaches it through the stored session.
    second.chats.interrupt(&user("anna"), &id, &op("stop")).await.unwrap();
    until(&machine, "interrupt", |agent| agent.interrupts == 1).await;
    first.stop().await;
    machine.says(Update::Ended(End::Cancelled));
    second.reaches(&id, SessionState::Idle).await;
    assert_eq!(machine.agent().prompts.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn waiting_messages_survive_a_restart() {
    let (world, machine) = (world(), Machine::default());
    let first = Process::start(&world, &machine);
    let id = first.session().await;
    first.send(&id, "one", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    first.send(&id, "two", false).await;
    first.send(&id, "three", false).await;
    first.stop().await;

    let second = Process::start(&world, &machine);
    second.send(&id, "urgent", true).await;
    until(&machine, "interrupt", |agent| agent.interrupts == 1).await;
    for sent in 2..=4 {
        machine.says(Update::Ended(End::Done));
        until(&machine, "next prompt", |agent| agent.prompts.len() == sent).await;
    }
    assert_eq!(machine.agent().prompts, ["one", "urgent", "two", "three"]);
}

#[tokio::test(start_paused = true)]
async fn a_message_that_may_have_been_sent_is_not_sent_again() {
    let (world, machine) = (world(), Machine::default());
    let first = Process::start(&world, &machine);
    let id = first.session().await;
    machine.agent().refuses_prompts = true;
    first.send(&id, "build", false).await;
    first.reaches(&id, SessionState::Failed).await;
    assert_eq!(told(&first.entries(&id).await), ["user build Failed", "notice Error"]);

    machine.agent().refuses_prompts = false;
    first.send(&id, "again", false).await;
    until(&machine, "prompt", |agent| agent.prompts == ["again"]).await;
    machine.breaks();
    first.reaches(&id, SessionState::Failed).await;
    let entries = first.entries(&id).await;
    assert!(matches!(entries[2].kind, EntryKind::User { delivery: Delivery::Sent, .. }));
    assert_eq!(machine.agent().prompts.len(), 1);
}

/// The process dies at every write between the message and the running turn.
#[tokio::test(start_paused = true)]
async fn dying_while_a_message_is_sent_never_sends_it_twice() {
    for writes in 0..12 {
        let (world, machine) = (world(), Machine::default());
        let first = Process::start(&world, &machine);
        let id = first.session().await;
        first.send(&id, "build", false).await;
        world.traffic.die_after(writes, writes % 2 == 0);
        tokio::time::sleep(Duration::from_secs(1)).await;
        first.stop().await;
        world.traffic.revive();

        let second = Process::start(&world, &machine);
        tokio::time::sleep(Duration::from_secs(20)).await;
        let state = second.snapshot(&id).await.session.session.state;
        let prompts = machine.agent().prompts.len();
        assert!(prompts <= 1, "died at write {writes}");
        assert!(prompts == 1 || state == SessionState::Failed, "died at write {writes}: {state:?}");
        second.stop().await;
    }
}

/// The machine may come back days later. Until then somebody has to remember.
#[tokio::test(start_paused = true)]
async fn a_closed_session_ends_its_agent_even_out_of_reach() {
    for is_unreachable in [false, true] {
        let (world, machine) = (world(), Machine::default());
        let first = Process::start(&world, &machine);
        let id = first.session().await;
        first.send(&id, "build", false).await;
        until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
        first.send(&id, "more", false).await;
        first.stop().await;
        machine.agent().is_unreachable = is_unreachable;
        let second = Process::start(&world, &machine);
        second.chats.close(&user("anna"), &id).await.unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(second.snapshot(&id).await.session.session.state, SessionState::Closed);
        assert_eq!(told(&second.entries(&id).await), ["user build Sent", "user more Failed"]);
        let late = second.chats.send(&user("anna"), &id, &op("late"), "late".into(), false).await;
        assert!(late.is_err());
        if is_unreachable {
            assert!(is_followed(&world, &id).await && place(&world, &id).await.is_some());
            second.stop().await;
            let _third = Process::start(&world, &machine);
            tokio::time::sleep(Duration::from_secs(3600)).await;
            assert!(machine.agent().connections[0].is_some());
            machine.agent().is_unreachable = false;
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
        assert!(machine.agent().connections[0].is_none());
        assert!(!is_followed(&world, &id).await);
        assert_eq!(place(&world, &id).await, None);
    }
}

/// No follower has the agent of a quiet session after a restart.
#[tokio::test(start_paused = true)]
async fn closing_a_quiet_session_after_a_restart_ends_its_agent() {
    for is_elsewhere in [false, true] {
        let (world, machine) = (world(), Machine::default());
        let elsewhere = machine.elsewhere();
        let first = Process::start(&world, &machine);
        let id = first.session().await;
        first.send(&id, "build", false).await;
        until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
        machine.says(Update::Ended(End::Done));
        first.reaches(&id, SessionState::Idle).await;
        first.stop().await;
        assert!(machine.agent().connections[0].is_some(), "a restart does not end it");
        assert!(!is_followed(&world, &id).await);

        let second = Process::start(&world, if is_elsewhere { &elsewhere } else { &machine });
        second.chats.close(&user("anna"), &id).await.unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        if is_elsewhere {
            assert!(place(&world, &id).await.is_some(), "its directory stays meanwhile");
            let _third = Process::start(&world, &machine);
            until(&machine, "ended", |agent| agent.connections[0].is_none()).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert!(machine.agent().connections[0].is_none());
        assert!(!is_followed(&world, &id).await);
        assert_eq!(place(&world, &id).await, None);
    }
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_agent_is_ended_when_its_machine_returns() {
    let (world, machine) = (world(), Machine::default());
    let first = Process::start(&world, &machine);
    let id = first.session().await;
    first.send(&id, "loop", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    first.stop().await;
    machine.agent().is_unreachable = true;
    let second = Process::start(&world, &machine);
    second.chats.interrupt(&user("anna"), &id, &op("stop")).await.unwrap();
    interrupted_an_hour_ago(&world, &id).await;
    second.reaches(&id, SessionState::Idle).await;
    assert!(machine.agent().connections[0].is_some());
    machine.agent().is_unreachable = false;
    until(&machine, "ended", |agent| agent.connections[0].is_none()).await;

    second.send(&id, "again", false).await;
    until(&machine, "prompt", |agent| agent.prompts.len() == 2).await;
    assert!(machine.agent().opened[1].is_some(), "it goes on where it was");
}

#[tokio::test(start_paused = true)]
async fn who_lost_the_agent_can_allow_nothing() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    process.send(&id, "clean", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    machine.says(ask());
    process.reaches(&id, SessionState::NeedsYou).await;
    let question = process.entries(&id).await.pop().unwrap();
    machine.agent().is_forbidden = true;
    let (anna, allow) = (user("anna"), Answer::Permission { answer: "allow".into() });
    let refused = process.chats.answer(&anna, &id, &op("yes"), &question.id, allow.clone()).await;
    assert!(matches!(refused, Err(Error::NotFound(_))), "{refused:?}");
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(process.entries(&id).await.pop().unwrap(), question);
    assert!(machine.agent().answers.is_empty());

    machine.agent().is_forbidden = false;
    process.chats.answer(&anna, &id, &op("yes"), &question.id, allow).await.unwrap();
    until(&machine, "answer", |agent| !agent.answers.is_empty()).await;
}

#[tokio::test(start_paused = true)]
async fn a_message_that_waited_is_not_sent_for_who_lost_the_agent() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    process.send(&id, "one", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    process.send(&id, "two", false).await;
    machine.agent().is_forbidden = true;
    machine.says(Update::Ended(End::Done));
    process.reaches(&id, SessionState::Failed).await;
    let expected = ["user one Sent", "user two Queued", "notice Error"];
    assert_eq!(told(&process.entries(&id).await), expected);
    assert_eq!(machine.agent().prompts, ["one"]);

    machine.agent().is_forbidden = false;
    process.send(&id, "three", false).await;
    until(&machine, "prompt", |agent| agent.prompts.len() == 2).await;
    assert_eq!(machine.agent().prompts, ["one", "two"]);
}

#[tokio::test(start_paused = true)]
async fn after_a_failed_turn_or_an_exit_the_next_message_gets_a_new_agent() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    process.send(&id, "one", false).await;
    until(&machine, "prompt", |agent| agent.prompts.len() == 1).await;
    machine.says(Update::Ended(End::Failed("agent process has exited".into())));
    process.reaches(&id, SessionState::Failed).await;

    process.send(&id, "two", false).await;
    until(&machine, "prompt", |agent| agent.prompts.len() == 2).await;
    machine.says(Update::Ended(End::Done));
    process.reaches(&id, SessionState::Idle).await;
    machine.breaks();

    process.send(&id, "three", false).await;
    until(&machine, "prompt", |agent| agent.prompts.len() == 3).await;
    let agent = machine.agent();
    // Each goes on in the session of the one before.
    let place = |connection: usize| Some(json!({"connection": connection, "version": 0}));
    assert_eq!(agent.opened, [None, place(0), place(1)]);
    assert!(agent.connections[0].is_none() && agent.connections[2].is_some());
}

#[tokio::test(start_paused = true)]
async fn a_message_waits_for_an_agent_that_cannot_be_started_right_now() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    machine.agent().failing_starts = 3;
    process.send(&id, "one", false).await;
    until(&machine, "prompt", |agent| agent.prompts == ["one"]).await;
    assert_eq!(machine.agent().slots, 1, "each failed start gave its slot back");
    assert_eq!(told(&process.entries(&id).await).len(), 1, "nobody has to be told");
    process.stop().await;
}

/// It does not wait for ever without a word.
#[tokio::test(start_paused = true)]
async fn whoever_waits_long_for_an_agent_is_told() {
    let (world, machine) = (world(), Machine::default());
    machine.agent().failing_starts = 1;
    machine.agent().is_unreachable = true;
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    process.send(&id, "one", false).await;
    let mut session = stored(&world, &id).await;
    session["work"]["queue"][0]["at"] = json!(Utc::now() - TimeDelta::hours(1));
    world.stores.sessions.put(&serde_json::from_value::<StoredSession>(session).unwrap()).await.unwrap();
    machine.agent().is_unreachable = false;
    process.reaches(&id, SessionState::Failed).await;
    assert_eq!(told(&process.entries(&id).await), ["user one Queued", "notice Error"]);
    assert_eq!(machine.agent().slots, 0);
    process.stop().await;
}

/// Else it would go on with the policy, instructions and grants it began with.
#[tokio::test(start_paused = true)]
async fn an_agent_whose_definition_changed_is_started_anew() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    for (number, text) in ["one", "two", "three"].into_iter().enumerate() {
        if text == "three" {
            machine.agent().version += 1;
        }
        process.send(&id, text, false).await;
        until(&machine, "prompt", |agent| agent.prompts.len() == number + 1).await;
        machine.says(Update::Ended(End::Done));
        process.reaches(&id, SessionState::Idle).await;
    }
    let agent = machine.agent();
    assert_eq!(agent.prompts, ["one", "two", "three"]);
    // The second goes on in the session of the first.
    assert_eq!(agent.opened, [None, Some(json!({"connection": 0, "version": 0}))]);
    assert!(agent.connections[0].is_none() && agent.connections[1].is_some());
}

#[tokio::test(start_paused = true)]
async fn a_permission_between_two_turns_is_refused_and_holds_nothing_up() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    process.send(&id, "build", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    machine.says(Update::Ended(End::Done));
    process.reaches(&id, SessionState::Idle).await;
    machine.says(ask());
    until(&machine, "refusal", |agent| agent.answers == [(json!(7), None)]).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(process.snapshot(&id).await.session.session.state, SessionState::Idle);
    process.send(&id, "more", false).await;
    until(&machine, "second prompt", |agent| agent.prompts == ["build", "more"]).await;
    assert_eq!(machine.agent().answers.len(), 1);
    let EntryKind::Notice { text, .. } = &process.entries(&id).await[1].kind else { panic!() };
    assert!(text.ends_with("refused it: rm -r build"), "{text}");
}

/// The agent hears neither the answers nor that it should stop.
#[tokio::test(start_paused = true)]
async fn a_turn_ends_in_time_while_the_socket_is_down() {
    for is_closed in [false, true] {
        let (world, machine) = (world(), Machine::default());
        let process = Process::start(&world, &machine);
        let id = process.session().await;
        process.send(&id, "clean", false).await;
        until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
        for request in 0..8 {
            let Update::Ask { title, options, .. } = ask() else { panic!() };
            machine.says(Update::Ask { request: json!(request), title, options });
        }
        process.reaches(&id, SessionState::NeedsYou).await;
        machine.agent().is_deaf = true;
        process.chats.interrupt(&user("anna"), &id, &op("stop")).await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        if is_closed {
            process.chats.close(&user("anna"), &id).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(if is_closed { 15 } else { 90 })).await;
        assert!(machine.agent().connections[0].is_none());
        let state = if is_closed { SessionState::Closed } else { SessionState::Idle };
        assert_eq!(process.snapshot(&id).await.session.session.state, state);
    }
}

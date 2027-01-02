//! A session exists for its owner only.

use carrier_chat::{Answer, Page, Scope, Seen, SessionChange, SessionState};
use carrier_core::model::Caller;
use carrier_core::Error;

use crate::machine::{until, user, Machine, Process};
use crate::support::{op, world};

#[tokio::test(start_paused = true)]
async fn another_user_finds_nothing() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    let entry = process.send(&id, "build", false).await.id;
    let (chats, ben) = (&process.chats, user("ben"));
    let cursor = process.snapshot(&id).await.cursor;
    let allow = Answer::Permission { answer: "allow".into() };
    let seen = Seen { pos: 1, plan_rev: 1 };
    let refused = [
        chats.get(&ben, &id).await.err(),
        chats.change(&ben, &id, SessionChange::default()).await.err(),
        chats.close(&ben, &id).await.err(),
        chats.entries(&ben, &id, Page::After(0), 10).await.err(),
        chats.output(&ben, &id, &entry).await.err(),
        chats.send(&ben, &id, &op("x"), "hi".into(), false).await.err(),
        chats.interrupt(&ben, &id, &op("x")).await.err(),
        chats.answer(&ben, &id, &op("x"), &entry, allow).await.err(),
        chats.seen(&ben, &id, &op("x"), seen).await.err(),
        chats.watch(&ben, &id, cursor).await.err(),
        chats.get(&Caller::System, &id).await.err(),
    ];
    for (n, error) in refused.iter().enumerate() {
        assert!(matches!(error, Some(Error::NotFound(_))), "{n}: {error:?}");
    }
    assert!(chats.list(&ben, Scope::All).await.unwrap().is_empty());
    assert_eq!(chats.list(&user("anna"), Scope::All).await.unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_repeated_request_is_done_once() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    assert_eq!(process.session().await, id);
    let sent = process.send(&id, "build", false).await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    assert_eq!(process.send(&id, "build", false).await.id, sent.id);
    process.reaches(&id, SessionState::Working).await;
    assert_eq!(process.entries(&id).await.len(), 1);
    assert_eq!(machine.agent().prompts.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn what_is_too_big_is_refused() {
    let (world, machine) = (world(), Machine::default());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    let long = process.chats.send(&user("anna"), &id, &op("x"), "x".repeat(300_000), false).await;
    assert!(matches!(long, Err(Error::Invalid(_))));
    let title = SessionChange { title: Some("x".repeat(201)), ..SessionChange::default() };
    assert!(matches!(process.chats.change(&user("anna"), &id, title).await, Err(Error::Invalid(_))));
}

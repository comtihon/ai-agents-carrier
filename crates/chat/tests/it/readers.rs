//! Who follows the live changes ends up with what is stored, whatever failed on
//! the way. The process, and with it the log, stays the same.

use std::collections::BTreeMap;

use carrier_chat::{Author, Change, Chat, Cursor, Entry, EntryKind, Event, Frame, Plan, PlanOp, SessionView};
use carrier_core::Result;

use crate::replay::play;
use crate::support::{begin, inserts, world, writes};

/// What a client has on its screen.
#[derive(Debug, PartialEq)]
struct Client {
    session: SessionView,
    plan: Plan,
    entries: BTreeMap<String, Entry>,
}

async fn load(chat: &Chat) -> (Client, Cursor) {
    let now = chat.snapshot().await.unwrap();
    let entries = now.entries.into_iter().map(|entry| (entry.id.clone(), entry)).collect();
    (Client { session: now.session, plan: now.plan, entries }, now.cursor)
}

/// Does with all new events what the protocol says.
async fn follow((client, cursor): &mut (Client, Cursor), chat: &Chat) {
    if *cursor == chat.log().cursor() {
        return;
    }
    for (next, event) in chat.log().after(cursor).await {
        *cursor = next;
        match &*event {
            Event::Reset => {
                (*client, *cursor) = load(chat).await;
                return;
            }
            Event::Draft(_) => {}
            Event::Session(session) => client.session = (**session).clone(),
            Event::Plan(plan) => client.plan = plan.clone(),
            Event::Entry(entry) => drop(client.entries.insert(entry.id.clone(), entry.clone())),
            Event::Append(append) => {
                let entry = client.entries.get_mut(&append.entry).unwrap();
                let EntryKind::Agent { text, .. } = &mut entry.kind else { panic!("{entry:?}") };
                let length = text.encode_utf16().count() as u64;
                assert_eq!((append.rev, append.offset), (entry.rev + 1, length), "a gap");
                text.push_str(&append.text);
                entry.rev = append.rev;
            }
        }
    }
}

/// Something of every kind; doing it again changes nothing.
async fn work(chat: &Chat) -> Result<()> {
    play(chat).await?;
    chat.update_session(|session| session.title = "Another title".into()).await?;
    chat.update_plan(&[PlanOp::SetGoal { goal: "Another goal".into() }], Author::Agent).await.map(drop)
}

#[tokio::test]
async fn a_reader_misses_nothing_when_a_write_fails() {
    for last_one_lands in [false, true] {
        let mut writes = 0;
        loop {
            let world = world();
            let chat = world.chat().await;
            chat.update_plan(&[begin("Build")], Author::Agent).await.unwrap();
            let mut reader = load(&chat).await;
            world.traffic.die_after(writes, last_one_lands);
            let failed = work(&chat).await.is_err();
            world.traffic.revive();
            follow(&mut reader, &chat).await;
            assert_eq!(reader.0, load(&chat).await.0, "failed at write {writes}, which landed: {last_one_lands}");
            work(&chat).await.unwrap();
            follow(&mut reader, &chat).await;
            assert_eq!(reader.0, load(&chat).await.0, "repeated after write {writes}, landed: {last_one_lands}");
            if !failed {
                break;
            }
            writes += 1;
        }
        assert!(writes > 10, "only {writes} places to fail at were tried");
    }
}

/// A write whose answer timed out can land after the readers looked.
#[tokio::test]
async fn a_reader_gets_what_landed_late() {
    let world = world();
    let chat = world.chat().await;
    let connection = chat.connect("c").await.unwrap().number;
    let id = chat.apply(connection, &[inserts(1, vec![writes("a")])]).await.unwrap().remove(0).id;
    let more = Frame { number: 2, updates: vec![(id, Change::Append("b".into()))], inserts: Vec::new() };
    let mut reader = load(&chat).await;

    world.traffic.die_after(0, false);
    chat.apply(connection, std::slice::from_ref(&more)).await.unwrap_err();
    follow(&mut reader, &chat).await;
    // The entry is written now, the session is not.
    world.traffic.die_after(1, false);
    world.reopen(&chat).await.apply(connection, std::slice::from_ref(&more)).await.unwrap_err();
    world.traffic.revive();
    chat.apply(connection, &[more]).await.unwrap();
    follow(&mut reader, &chat).await;
    assert_eq!(reader.0, load(&chat).await.0);
}

/// Otherwise one client with a wrong request makes all others load again.
#[tokio::test]
async fn a_refused_change_is_no_news_to_readers() {
    let world = world();
    let chat = world.chat().await;
    let before = chat.log().cursor();
    chat.update_plan(&[PlanOp::SetGoal { goal: String::new() }], Author::Agent).await.unwrap_err();
    assert_eq!(chat.log().cursor(), before);
}

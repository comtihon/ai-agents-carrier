use carrier_chat::{Append, Change, Chat, Entry, EntryKind, EntryPage, Event, Frame, StoredSession, ToolUpdate};
use carrier_core::ports::BlobStore;
use carrier_core::{json, Value};

use crate::support::{inserts, op, runs, says, world, writes};

fn positions(entries: &[Entry]) -> (usize, u64, u64) {
    (entries.len(), entries[0].pos, entries[entries.len() - 1].pos)
}

#[tokio::test]
async fn a_session_of_10_000_entries_opens_with_two_pages() {
    let world = world();
    let id = world.chat().await.id().to_owned();
    let entry = |pos: u64| {
        json!({"id": format!("{pos}-o{pos}"), "pos": pos, "at": "2026-12-31T10:00:00Z", "rev": 1, "kind": "notice",
            "level": "info", "text": "x"})
    };
    // Straight into the store: 9,990 entries, the last page being incomplete.
    for page in 1..=200_u64 {
        let entries: Vec<Value> = (page * 50 - 49..=(page * 50).min(9_990)).map(entry).collect();
        let page: EntryPage =
            serde_json::from_value(json!({"id": format!("{id}:{page}"), "entries": entries})).unwrap();
        world.stores.pages.insert(&page).await.unwrap();
    }
    let mut session = serde_json::to_value(world.stores.sessions.get(&id).await.unwrap()).unwrap();
    session["last_page"] = json!(200);
    let session: StoredSession = serde_json::from_value(session).unwrap();
    world.stores.sessions.put(&session).await.unwrap();

    let chat = Chat::open(world.stores.clone(), &id).await.unwrap();
    world.traffic.reads::<EntryPage>();
    assert_eq!(positions(&chat.snapshot().await.unwrap().entries), (50, 9_941, 9_990));
    assert_eq!(world.traffic.reads::<EntryPage>(), 2);
    for n in 0..10 {
        chat.add(&op(n), says("x")).await.unwrap();
    }
    world.traffic.reads::<EntryPage>();
    assert_eq!(positions(&chat.snapshot().await.unwrap().entries), (50, 9_951, 10_000));
    assert_eq!(world.traffic.reads::<EntryPage>(), 2, "a full last page, and the look whether there is another");

    assert_eq!(positions(&chat.entries_before(5_021, 1_000).await.unwrap()), (100, 4_921, 5_020));
    assert_eq!(positions(&chat.entries_after(5_020, 30).await.unwrap()), (30, 5_021, 5_050));
    assert_eq!(positions(&chat.entries_after(9_995, 30).await.unwrap()), (5, 9_996, 10_000));
    assert!(chat.entries_before(1, 30).await.unwrap().is_empty());
    assert!(chat.entries_after(10_000, 30).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_entry_on_the_wire() {
    let world = world();
    let chat = world.chat().await;
    let entry = chat.add(&op("m-1"), says("Hello")).await.unwrap();
    let mut wire = serde_json::to_value(Event::Entry(entry)).unwrap();
    wire["data"]["at"].take();
    assert_eq!(
        wire,
        json!({"event": "entry", "data": {
            "id": "1-om-1", "pos": 1, "at": null, "rev": 1, "plan_item": null, "blob": null,
            "kind": "user", "text": "Hello", "attachments": [], "delivery": "queued",
        }})
    );
}

/// What a client does with the events, as the protocol says.
fn follow(text: &mut String, event: &Event) {
    match event {
        Event::Entry(entry) => {
            let EntryKind::Agent { text: whole, .. } = &entry.kind else { return };
            text.clone_from(whole);
        }
        Event::Append(Append { offset, text: more, .. }) => {
            let length = text.encode_utf16().count() as u64;
            if length < offset + more.encode_utf16().count() as u64 {
                assert_eq!(length, *offset, "a gap");
                text.push_str(more);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn text_being_written_arrives_as_appends() {
    let world = world();
    let chat = world.chat().await;
    let start = chat.log().cursor();
    let connection = chat.connect("c").await.unwrap().number;
    let id = chat.apply(connection, &[inserts(1, vec![writes("Grüße ")])]).await.unwrap().remove(0).id;
    for (number, change) in [(2, Change::Append("🙂".into())), (3, Change::Append("!".into())), (4, Change::Finish)] {
        chat.apply(connection, &[Frame { number, updates: vec![(id.clone(), change)], inserts: Vec::new() }])
            .await
            .unwrap();
    }
    let events: Vec<_> = chat.log().after(&start).await.into_iter().map(|(_, event)| event).collect();
    let append = |offset, text: &str| Event::Append(Append { entry: id.clone(), offset, text: text.into() });
    assert_eq!((&*events[1], &*events[2]), (&append(6, "🙂"), &append(8, "!")));
    let mut text = String::new();
    // Twice, as after a reconnection.
    for event in events.iter().chain(&events[1..]) {
        follow(&mut text, event);
        follow(&mut text, event);
    }
    assert_eq!(text, "Grüße 🙂!");
}

#[tokio::test]
async fn long_text_goes_to_the_blob_store_and_stays_whole() {
    let world = world();
    let chat = world.chat().await;
    let connection = chat.connect("c").await.unwrap().number;
    let id = chat.apply(connection, &[inserts(1, vec![runs("make")])]).await.unwrap().remove(0).id;
    let change = |number, change| Frame { number, updates: vec![(id.clone(), change)], inserts: Vec::new() };
    let part = "ü".repeat(20 * 1024);
    let start = chat.log().cursor();
    for number in 2..=4 {
        chat.apply(connection, &[change(number, Change::Append(part.clone()))]).await.unwrap();
    }
    let entry = chat.snapshot().await.unwrap().entries.remove(0);
    let EntryKind::Tool(call) = &entry.kind else { panic!("{entry:?}") };
    assert_eq!((call.output.len(), entry.blob.as_ref().unwrap().size), (4 * 1024, 3 * 40 * 1024));
    assert_eq!(chat.whole_text(&id).await.unwrap(), part.repeat(3));
    assert_eq!(world.blobs.list("chat/").await.unwrap().len(), 1, "replaced texts are deleted");
    let events = chat.log().after(&start).await;
    assert!(matches!(*events[2].1, Event::Entry(_)), "nothing is appended to a beginning");

    let short = ToolUpdate { output: Some("ok".into()), ..ToolUpdate::default() };
    chat.apply(connection, &[change(5, Change::Tool(short))]).await.unwrap();
    assert_eq!(chat.whole_text(&id).await.unwrap(), "ok");
    assert!(world.blobs.list("chat/").await.unwrap().is_empty());
}

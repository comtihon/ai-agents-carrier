use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use carrier_chat::{
    Append, Change, Chat, ChatStores, Entry, EntryKind, EntryPage, Event, Frame, StoredSession, ToolCall, ToolUpdate,
};
use carrier_core::ports::{BlobStore, ByteStream, Repository};
use carrier_core::{json, Error, Result, Value};
use chrono::{DateTime, Utc};

use crate::support::{anna, inserts, op, runs, says, world, writes};

fn positions(entries: &[Entry]) -> (usize, u64, u64) {
    (entries.len(), entries[0].pos, entries[entries.len() - 1].pos)
}

#[tokio::test]
async fn a_session_of_10_000_entries_opens_with_two_pages() {
    let world = world();
    let id = world.chat().await.id().to_owned();
    let entry = |pos: u64| {
        json!({"id": format!("{pos}-o{pos}"), "pos": pos, "at": "2026-01-01T10:00:00Z", "rev": 1, "kind": "notice",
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
        chat.add(&anna(), &op(n), says("x")).await.unwrap();
    }
    assert_eq!(world.traffic.reads::<EntryPage>(), 10, "a repeat is not looked for among older entries");
    assert_eq!(positions(&chat.snapshot().await.unwrap().entries), (50, 9_951, 10_000));
    assert_eq!(world.traffic.reads::<EntryPage>(), 2, "a full last page, and the look whether there is another");

    assert_eq!(positions(&chat.entries_before(5_021, 1_000).await.unwrap()), (100, 4_921, 5_020));
    assert_eq!(positions(&chat.entries_after(5_020, 30).await.unwrap()), (30, 5_021, 5_050));
    assert_eq!(positions(&chat.entries_after(9_995, 30).await.unwrap()), (5, 9_996, 10_000));
    for behind in [10_001, u64::MAX] {
        assert_eq!(positions(&chat.entries_before(behind, 30).await.unwrap()), (30, 9_971, 10_000));
    }
    assert!(chat.entries_before(1, 30).await.unwrap().is_empty());
    assert!(chat.entries_after(10_000, 30).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_entry_on_the_wire() {
    let world = world();
    let chat = world.chat().await;
    let entry = chat.add(&anna(), &op("m-1"), says("Hello")).await.unwrap();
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
fn follow((own, text): &mut (u64, String), event: &Event) {
    match event {
        Event::Entry(entry) => {
            let (EntryKind::Agent { text: whole, .. } | EntryKind::Tool(ToolCall { output: whole, .. })) = &entry.kind
            else {
                return;
            };
            if entry.rev > *own {
                (*own, *text) = (entry.rev, whole.clone());
            }
        }
        Event::Append(Append { rev, offset, text: more, .. }) if rev > own => {
            assert_eq!((*rev, *offset), (*own + 1, text.encode_utf16().count() as u64), "a gap");
            text.push_str(more);
            *own = *rev;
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
    let append = |rev, offset, text: &str| Event::Append(Append { entry: id.clone(), rev, offset, text: text.into() });
    assert_eq!((&*events[1], &*events[2]), (&append(2, 6, "🙂"), &append(3, 8, "!")));
    let mut text = (0, String::new());
    // Twice, as after a reconnection.
    for event in events.iter().chain(&events[1..]) {
        follow(&mut text, event);
        follow(&mut text, event);
    }
    assert_eq!(text, (4, "Grüße 🙂!".to_owned()));
}

/// By its length alone, the old text would fit the new output.
#[tokio::test]
async fn an_old_append_does_not_fit_an_output_that_was_replaced() {
    let world = world();
    let chat = world.chat().await;
    let connection = chat.connect("c").await.unwrap().number;
    let id = chat.apply(connection, &[inserts(1, vec![runs("make")])]).await.unwrap().remove(0).id;
    let start = chat.log().cursor();
    let replaced = ToolUpdate { output: Some("ok".into()), ..ToolUpdate::default() };
    let changes = [Change::Append("12".into()), Change::Append("34".into()), Change::Tool(replaced)];
    for (number, change) in (2..).zip(changes) {
        chat.apply(connection, &[Frame { number, updates: vec![(id.clone(), change)], inserts: Vec::new() }])
            .await
            .unwrap();
    }
    let events = chat.log().after(&start).await;
    let Event::Append(late) = &*events[1].1 else { panic!("{events:?}") };
    assert_eq!((late.rev, late.offset), (3, 2));
    let mut text = (1, String::new());
    for (_, event) in events.iter().chain(&events[1..2]) {
        follow(&mut text, event);
    }
    assert_eq!(text, (4, "ok".to_owned()));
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
    let stored: u64 = world.blobs.list("chat/").await.unwrap().iter().map(|(_, size)| size).sum();
    assert_eq!(stored, 3 * 40 * 1024, "each part is there once");
    let events = chat.log().after(&start).await;
    assert!(matches!(*events[2].1, Event::Entry(_)), "nothing is appended to a beginning");

    let short = ToolUpdate { output: Some("ok".into()), ..ToolUpdate::default() };
    chat.apply(connection, &[change(5, Change::Tool(short))]).await.unwrap();
    assert_eq!(chat.whole_text(&id).await.unwrap(), "ok");
    assert!(world.blobs.list("chat/").await.unwrap().is_empty());
}

/// Nothing stored is read or written again for what is added, and nothing
/// received is lost when a write fails.
#[tokio::test]
async fn a_long_answer_costs_about_its_own_size() {
    let world = world();
    let mut chat = world.chat().await;
    let connection = chat.connect("c").await.unwrap().number;
    let id = chat.apply(connection, &[inserts(1, vec![writes("")])]).await.unwrap().remove(0).id;
    let mut whole = String::new();
    for number in 2..=1_001_u64 {
        let more = format!("{number:>1024}");
        whole.push_str(&more);
        let frame = Frame { number, updates: vec![(id.clone(), Change::Append(more))], inserts: Vec::new() };
        if number % 7 == 0 {
            world.traffic.die_after(number as usize % 2, number % 3 == 0);
            chat.apply(connection, std::slice::from_ref(&frame)).await.unwrap_err();
            world.traffic.revive();
            chat = world.reopen(&chat).await;
        }
        chat.apply(connection, &[frame]).await.unwrap();
    }
    let traffic = world.traffic.blob_bytes();
    assert!(chat.whole_text(&id).await.unwrap() == whole);
    assert_eq!(chat.snapshot().await.unwrap().entries[0].blob.as_ref().unwrap().size, whole.len() as u64);
    assert!(traffic < 2 * whole.len() as u64, "{traffic} bytes for {}", whole.len());
}

#[tokio::test]
async fn an_entry_says_that_its_input_was_cut() {
    let world = world();
    let chat = world.chat().await;
    let connection = chat.connect("c").await.unwrap().number;
    let entry = chat.apply(connection, &[inserts(1, vec![runs(&"x".repeat(70_000))])]).await.unwrap().remove(0);
    let EntryKind::Tool(call) = &entry.kind else { panic!("{entry:?}") };
    assert!(call.input.len() < 5_000);
    assert!(call.input.ends_with("the whole input had 70000 bytes]"), "{}", &call.input[4_000..]);
}

/// Blobs that are gone, because their entry has just got another text.
struct AlwaysLate {
    pages: Arc<dyn Repository<EntryPage>>,
    page: String,
    reads: AtomicUsize,
}

#[async_trait]
impl BlobStore for AlwaysLate {
    async fn write(&self, _: &str, _: ByteStream) -> Result<(String, u64)> {
        unimplemented!()
    }
    async fn read(&self, key: &str) -> Result<ByteStream> {
        let n = self.reads.fetch_add(1, Ordering::SeqCst);
        let mut page = json!(self.pages.get(&self.page).await?.unwrap());
        page["entries"][0]["blob"]["key"] = json!(format!("chat/{n}"));
        self.pages.put(&serde_json::from_value(page).unwrap()).await?;
        Err(Error::not_found("blob", key))
    }
    async fn list(&self, _: &str) -> Result<Vec<(String, u64)>> {
        unimplemented!()
    }
    async fn delete_prefix(&self, _: &str) -> Result<()> {
        unimplemented!()
    }
    async fn delete_older(&self, _: &str, _: DateTime<Utc>) -> Result<u64> {
        unimplemented!()
    }
}

#[tokio::test]
async fn a_text_that_always_changes_is_given_up() {
    let world = world();
    let chat = world.chat().await;
    let text = says("x".repeat(100 * 1024));
    let id = chat.add(&anna(), &op("1"), text).await.unwrap().id;
    let (pages, page) = (Arc::clone(&world.stores.pages), format!("{}:1", chat.id()));
    let late = Arc::new(AlwaysLate { pages, page, reads: AtomicUsize::new(0) });
    let stores = ChatStores { blobs: late.clone(), ..world.stores.clone() };
    let chat = Chat::open(stores, chat.id()).await.unwrap();
    assert!(matches!(chat.whole_text(&id).await, Err(Error::NotFound(_))));
    let reads = late.reads.load(Ordering::SeqCst);
    assert!((2..100).contains(&reads), "{reads}");
}

use std::collections::BTreeSet;

use carrier_chat::{Author, Change, Frame};
use futures::future::join_all;

use crate::support::{anna, begin, inserts, op, says, world, writes};

/// Each writer is a process of its own, so only the stored versions keep them
/// apart.
#[tokio::test]
async fn processes_that_write_at_the_same_time_lose_nothing() {
    let world = world();
    let chat = world.chat().await;
    let connection = chat.connect("c").await.unwrap().number;
    let text = chat.apply(connection, &[inserts(1, vec![writes("")])]).await.unwrap().remove(0).id;

    let people = (0..3).map(|person| {
        let world = &world;
        let chat = &chat;
        async move {
            let chat = world.reopen(chat).await;
            for n in 0..20 {
                chat.add(&anna(), &op(format!("{person}-{n}")), says(format!("{person}-{n}"))).await.unwrap();
                if n % 10 == 0 {
                    chat.update_plan(&[begin("Item")], Author::User(person.to_string())).await.unwrap();
                }
            }
        }
    });
    let agent = async {
        for number in 2..=21 {
            let updates = vec![(text.clone(), Change::Append("x".into()))];
            chat.apply(connection, &[Frame { number, updates, inserts: Vec::new() }]).await.unwrap();
        }
    };
    tokio::join!(join_all(people), agent);

    let entries = chat.entries_after(0, 100).await.unwrap();
    assert_eq!(entries.iter().map(|e| e.pos).collect::<Vec<_>>(), (1..=61).collect::<Vec<_>>());
    assert_eq!(entries.iter().map(|e| &e.id).collect::<BTreeSet<_>>().len(), 61);
    assert_eq!(chat.whole_text(&text).await.unwrap(), "x".repeat(20));
    let plan = chat.plan().await.unwrap();
    assert_eq!(plan.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["1", "2", "3", "4", "5", "6"]);
}

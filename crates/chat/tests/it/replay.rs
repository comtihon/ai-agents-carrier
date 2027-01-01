//! Frames of the agent are sent again until they are stored. Whatever was
//! written before the process died, the result is that of one clean run.

use carrier_chat::{Author, Change, Chat, Entry, EntryKind, Frame, ItemStatus, SessionState, ToolStatus, ToolUpdate};
use carrier_core::{Error, Result};

use crate::support::{anna, asks, begin, inserts, op, runs, says, world, writes, World};

const FRAMES: u64 = 5;

/// The id of the newest entry like this.
async fn newest(chat: &Chat, like: impl Fn(&EntryKind) -> bool) -> Result<String> {
    let entries = chat.snapshot().await?.entries;
    Ok(entries.into_iter().rev().find(|entry| like(&entry.kind)).unwrap().id)
}

async fn frame(chat: &Chat, number: u64) -> Result<Frame> {
    let is_text = |kind: &EntryKind| matches!(kind, EntryKind::Agent { .. });
    let mut frame = Frame { number, ..Frame::default() };
    match number {
        1 => frame.inserts.push(writes("I ")),
        2 => frame.updates.push((newest(chat, is_text).await?, Change::Append("look".into()))),
        3 => frame.updates.push((newest(chat, is_text).await?, Change::Append(" at it".into()))),
        // The last place of one page and the first of the next.
        4 => {
            frame.updates.push((newest(chat, is_text).await?, Change::Finish));
            frame.inserts = vec![runs("make"), asks("Run make?")];
        }
        _ => {
            let update = ToolUpdate { status: Some(ToolStatus::InProgress), ..ToolUpdate::default() };
            let tool = newest(chat, |kind| matches!(kind, EntryKind::Tool(_))).await?;
            frame.updates.push((tool, Change::Tool(update)));
        }
    }
    Ok(frame)
}

/// Send what is missing, as the proxy does after a connection is taken up.
pub async fn play(chat: &Chat) -> Result<()> {
    let connection = chat.connect("c").await?;
    for number in connection.last_frame + 1..=FRAMES {
        chat.apply(connection.number, &[frame(chat, number).await?]).await?;
    }
    Ok(())
}

async fn prepared(world: &World) -> Chat {
    let chat = world.chat().await;
    chat.update_plan(&[begin("Build")], Author::Agent).await.unwrap();
    for n in 1..=48 {
        chat.add(&anna(), &op(n), says("x")).await.unwrap();
    }
    chat
}

/// Everything that may not depend on where the process died.
async fn outcome(chat: &Chat) -> impl PartialEq + std::fmt::Debug {
    let snapshot = chat.snapshot().await.unwrap();
    let entry = |e: Entry| (e.id, e.pos, e.rev, e.plan_item, e.kind);
    let entries: Vec<_> = chat.entries_after(0, 100).await.unwrap().into_iter().map(entry).collect();
    let items: Vec<_> = snapshot.plan.items.into_iter().map(|i| (i.status, i.question)).collect();
    (entries, items, snapshot.plan.history.len(), snapshot.session.session.state)
}

#[tokio::test]
async fn dying_between_any_two_writes_loses_and_repeats_nothing() {
    let clean = world();
    let chat = prepared(&clean).await;
    play(&chat).await.unwrap();
    let expected = outcome(&chat).await;
    let snapshot = chat.snapshot().await.unwrap();
    assert_eq!(snapshot.session.session.state, SessionState::NeedsYou);
    assert_eq!(snapshot.plan.items[0].status, ItemStatus::NeedsHuman);
    let last: Vec<_> = chat.entries_after(48, 100).await.unwrap();
    assert_eq!(last.iter().map(|e| e.pos).collect::<Vec<_>>(), [49, 50, 51]);
    assert_eq!(last[0].kind, EntryKind::Agent { text: "I look at it".into(), is_open: false });

    for last_one_lands in [false, true] {
        let mut writes = 0;
        loop {
            let world = world();
            let chat = prepared(&world).await;
            world.traffic.die_after(writes, last_one_lands);
            let died = play(&chat).await.is_err();
            world.traffic.revive();
            let chat = world.reopen(&chat).await;
            play(&chat).await.unwrap();
            assert_eq!(outcome(&chat).await, expected, "died at write {writes}, which landed: {last_one_lands}");
            if !died {
                break;
            }
            writes += 1;
        }
        assert!(writes > 10, "only {writes} places to die at were tried");
    }
}

#[tokio::test]
async fn a_replay_may_come_in_other_portions() {
    let world = world();
    let chat = world.chat().await;
    let connection = chat.connect("c").await.unwrap().number;
    let id = chat.apply(connection, &[inserts(1, vec![writes("")])]).await.unwrap().remove(0).id;
    let text = |number, more: &str| Frame {
        number,
        updates: vec![(id.clone(), Change::Append(more.into()))],
        inserts: Vec::new(),
    };
    // The entry is written, the number of the last frame is not.
    world.traffic.die_after(1, false);
    chat.apply(connection, &[text(2, "a"), text(3, "b")]).await.unwrap_err();
    world.traffic.revive();
    let chat = world.reopen(&chat).await;
    assert_eq!(chat.connect("c").await.unwrap().last_frame, 1);
    chat.apply(connection, &[text(2, "a"), text(3, "b"), text(4, "c")]).await.unwrap();
    assert_eq!(chat.whole_text(&id).await.unwrap(), "abc");
}

/// Every connection counts its frames from 1.
#[tokio::test]
async fn a_new_connection_is_not_taken_for_a_replay() {
    let world = world();
    let chat = world.chat().await;
    let first = chat.connect("c1").await.unwrap();
    chat.apply(first.number, &[inserts(1, vec![writes("one")])]).await.unwrap();
    let second = chat.connect("c2").await.unwrap();
    assert_eq!((second.number, second.last_frame), (2, 0));
    chat.apply(second.number, &[inserts(1, vec![writes("two")])]).await.unwrap();
    assert_eq!(chat.snapshot().await.unwrap().entries.len(), 2);
    let late = chat.apply(first.number, &[inserts(2, vec![writes("late")])]).await;
    assert!(matches!(late, Err(Error::Conflict(_))), "{late:?}");
}

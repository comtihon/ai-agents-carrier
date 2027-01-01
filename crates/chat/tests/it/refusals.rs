//! Frames that cannot be stored as they are.

use carrier_chat::{Change, Chat, EntryKind, Frame, NoticeLevel};
use carrier_core::{Error, Result};

use crate::support::{asks, inserts, runs, world, writes};

#[tokio::test]
async fn frames_with_a_gap_are_refused_whole() {
    let world = world();
    let chat = world.chat().await;
    let connection = chat.connect("c").await.unwrap().number;
    let frame = |number| inserts(number, vec![writes("x")]);
    for frames in [vec![frame(1), frame(3)], vec![frame(2)]] {
        let refused = chat.apply(connection, &frames).await;
        assert!(matches!(refused, Err(Error::Conflict(_))), "{refused:?}");
        assert!(chat.snapshot().await.unwrap().entries.is_empty());
    }
    let silent = Frame { number: 2, ..Frame::default() };
    assert_eq!(chat.apply(connection, &[frame(1), silent, frame(3)]).await.unwrap().len(), 2);
    assert_eq!(chat.connect("c").await.unwrap().last_frame, 3);
}

/// Frame 2 has three changes that fit nothing, and two things that do.
async fn play(chat: &Chat) -> Result<()> {
    let connection = chat.connect("c").await?;
    if connection.last_frame == 0 {
        chat.apply(connection.number, &[inserts(1, vec![runs("make"), asks("Run make?")])]).await?;
    }
    let entries = chat.entries_after(0, 2).await?;
    let (tool, permission) = (entries[0].id.clone(), entries[1].id.clone());
    let text = || Change::Append("done".into());
    let updates = vec![
        (permission, text()),
        (tool.clone(), Change::Finish),
        (tool, text()),
        ("7-f1.1.9".to_owned(), Change::Finish),
    ];
    let inserted =
        chat.apply(connection.number, &[Frame { number: 2, updates, inserts: vec![writes("Built.")] }]).await?;
    assert!(inserted.iter().all(|entry| entry.kind == writes("Built.")), "{inserted:?}");
    Ok(())
}

#[tokio::test]
async fn a_change_that_fits_nothing_is_left_out_with_a_notice() {
    for last_one_lands in [false, true] {
        let mut writes_before = 0;
        loop {
            let world = world();
            let chat = world.chat().await;
            world.traffic.die_after(writes_before, last_one_lands);
            // A failing store is no reason to leave anything out.
            let failed = play(&chat).await.is_err();
            world.traffic.revive();
            let chat = world.reopen(&chat).await;
            play(&chat).await.unwrap();

            let kinds: Vec<_> = chat.entries_after(0, 100).await.unwrap().into_iter().map(|e| e.kind).collect();
            let [EntryKind::Tool(tool), _, text, notices @ ..] = &kinds[..] else { panic!("{kinds:?}") };
            assert_eq!((tool.output.as_str(), text), ("done", &writes("Built.")));
            let is_warning = |kind: &EntryKind| matches!(kind, EntryKind::Notice { level: NoticeLevel::Warning, .. });
            assert!(notices.len() == 3 && notices.iter().all(is_warning), "{notices:?}");
            assert_eq!(chat.connect("c").await.unwrap().last_frame, 2);
            if !failed {
                break;
            }
            writes_before += 1;
        }
        assert!(writes_before > 6, "only {writes_before} places to die at were tried");
    }
}

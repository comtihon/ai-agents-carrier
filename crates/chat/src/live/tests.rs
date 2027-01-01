use std::time::Duration;

use super::*;
use crate::event::Append;

fn change(n: u64) -> Event {
    Event::Append(Append { entry: "1-f1.1.0".into(), rev: n + 2, offset: n, text: "x".into() })
}

#[tokio::test]
async fn a_reader_goes_on_where_it_stopped() {
    let log = LiveLog::default();
    let start = log.cursor();
    log.publish(change(0));
    log.publish(change(1));
    let seen = log.after(&start).await;
    assert_eq!(seen.iter().map(|(cursor, _)| cursor.seq).collect::<Vec<_>>(), [1, 2]);
    // Over the wire and back.
    let first: Cursor = seen[0].0.to_string().parse().unwrap();
    assert_eq!(log.after(&first).await, seen[1..]);
}

#[tokio::test(start_paused = true)]
async fn a_reader_who_has_everything_waits_for_the_next_change() {
    let log = LiveLog::default();
    let cursor = log.cursor();
    let later = async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        log.publish(change(0));
    };
    let (seen, ()) = tokio::join!(log.after(&cursor), later);
    assert_eq!(*seen[0].1, change(0));
}

#[tokio::test]
async fn an_unknown_or_too_old_cursor_resets() {
    let log = LiveLog::default();
    let start = log.cursor();
    for n in 0..KEPT as u64 {
        log.publish(change(n));
    }
    assert_eq!(log.after(&start).await.len(), KEPT, "the last 2,000 are kept");
    log.publish(change(0));
    let foreign = LiveLog::default().cursor();
    let future = Cursor { seq: 9_999, ..start.clone() };
    for cursor in [start, foreign, future] {
        assert_eq!(log.after(&cursor).await, [(log.cursor(), Arc::new(Event::Reset))], "{cursor}");
    }
}

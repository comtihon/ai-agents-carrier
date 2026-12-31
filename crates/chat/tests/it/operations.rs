use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use carrier_chat::{OpId, Operations};
use carrier_core::{json, Error, Result};

use crate::support::{op, says, world};

#[tokio::test(start_paused = true)]
async fn an_operation_is_done_once() {
    let world = world();
    let operations = Operations::new(world.store.key_values());
    let done = AtomicUsize::new(0);
    let send = |text: &'static str| {
        let (operations, done) = (&operations, &done);
        async move {
            let work = async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok(done.fetch_add(1, Ordering::SeqCst))
            };
            operations.once("anna:s", &op("m1"), &json!({"text": text}), work).await
        }
    };
    let (first, second) = tokio::join!(send("a"), send("a"));
    assert_eq!((first.unwrap(), second.unwrap()), (0, 0));
    assert_eq!(send("a").await.unwrap(), 0);
    assert!(matches!(send("b").await, Err(Error::Conflict(_))));
    assert_eq!(done.load(Ordering::SeqCst), 1);
    let other = operations.once("ben:s", &op("m1"), &json!({"text": "b"}), async { Ok(7) }).await;
    assert_eq!(other.unwrap(), 7, "clients are kept apart");
}

#[tokio::test(start_paused = true)]
async fn an_operation_that_failed_or_hung_may_be_repeated() {
    let world = world();
    let operations = Operations::new(world.store.key_values());
    let failed: Result<u32> =
        operations.once("s", &op("m"), &json!({}), async { Err(Error::Upstream("down".into())) }).await;
    assert_eq!(failed, Err(Error::Upstream("down".into())));
    let hung: Result<u32> = operations.once("s", &op("m"), &json!({}), std::future::pending()).await;
    assert!(matches!(hung, Err(Error::Unavailable(_))));
    assert_eq!(operations.once("s", &op("m"), &json!({}), async { Ok(1) }).await, Ok(1));
}

/// The process died after storing the message and before remembering that.
#[tokio::test]
async fn a_message_sent_again_is_there_once() {
    let world = world();
    let chat = world.chat().await;
    let first = chat.add(&op("m"), says("Hello")).await.unwrap();
    for n in 0..60 {
        chat.add(&op(n), says("x")).await.unwrap();
    }
    assert_eq!(chat.add(&op("m"), says("Hello")).await.unwrap(), first);
}

#[test]
fn an_op_id_is_a_plain_word() {
    assert!(OpId::parse("0b3f-A_1").is_ok());
    for bad in ["", "a b", "a/b", "a:b", "ü", &"x".repeat(65)] {
        assert!(OpId::parse(bad).is_err(), "{bad:?}");
    }
}

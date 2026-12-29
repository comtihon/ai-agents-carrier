use std::time::Duration;

use carrier_core::ports::{Lease, LeaseInfo};
use carrier_core::{json, Error, Object, Value};
use carrier_store::Store;
use chrono::{DateTime, TimeDelta, Utc};
use futures::FutureExt;

use crate::{at_once, conformance};

const TTL: Duration = Duration::from_secs(60);
const SHORT: Duration = Duration::from_millis(30);

conformance!(
    permits_are_limited_and_reentrant,
    waiters_are_served_in_order,
    a_dead_waiter_blocks_nobody,
    a_dead_holder_frees_its_permit,
    concurrent_callers_never_exceed_the_limit,
    everyone_waiting_gets_a_turn,
    releasing_leaves_the_queue_too,
    a_running_holder_registers_over_the_limit,
    details_follow_an_entry,
    keys_with_live_entries_are_listed,
);

fn at(second: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_760_000_000 + second, 0).unwrap()
}

fn holders(leases: &[Lease]) -> Vec<&str> {
    leases.iter().map(|lease| lease.holder.as_str()).collect()
}

async fn permits_are_limited_and_reentrant(store: Store) {
    let leases = store.leases();
    assert!(leases.acquire("k", "a", 2, TTL, at(0)).await.unwrap());
    assert!(leases.acquire("k", "b", 2, TTL, at(1)).await.unwrap());
    assert!(!leases.acquire("k", "c", 2, TTL, at(2)).await.unwrap());
    assert!(leases.acquire("k", "a", 2, TTL, at(3)).await.unwrap(), "already held");
    assert!(leases.acquire("other", "c", 1, TTL, at(2)).await.unwrap(), "keys are independent");
    let (held, waiting) = leases.inspect("k").await.unwrap();
    assert_eq!((holders(&held), holders(&waiting)), (vec!["a", "b"], vec!["c"]));
    assert_eq!(held[0].key, "k");
    assert!(held[0].expires_at > Utc::now() + TimeDelta::seconds(50));
    assert_eq!(leases.inspect("none").await.unwrap(), (vec![], vec![]));
}

async fn waiters_are_served_in_order(store: Store) {
    let leases = store.leases();
    assert!(leases.acquire("k", "a", 1, TTL, at(0)).await.unwrap());
    assert!(!leases.acquire("k", "late", 1, TTL, at(20)).await.unwrap());
    assert!(!leases.acquire("k", "early", 1, TTL, at(10)).await.unwrap());
    leases.release("k", "a").await.unwrap();
    assert!(!leases.acquire("k", "late", 1, TTL, at(20)).await.unwrap());
    assert!(!leases.acquire("k", "new", 1, TTL, at(30)).await.unwrap());
    assert!(leases.acquire("k", "early", 1, TTL, at(10)).await.unwrap());
    let (held, waiting) = leases.inspect("k").await.unwrap();
    assert_eq!((holders(&held), holders(&waiting)), (vec!["early"], vec!["late", "new"]));
}

async fn a_dead_waiter_blocks_nobody(store: Store) {
    let leases = store.leases();
    assert!(leases.acquire("k", "a", 1, TTL, at(0)).await.unwrap());
    assert!(!leases.acquire("k", "dead", 1, SHORT, at(1)).await.unwrap());
    assert!(!leases.acquire("k", "b", 1, TTL, at(2)).await.unwrap());
    leases.release("k", "a").await.unwrap();
    tokio::time::sleep(SHORT * 2).await;
    assert_eq!(holders(&leases.inspect("k").await.unwrap().1), ["b"]);
    assert!(leases.acquire("k", "b", 1, TTL, at(2)).await.unwrap());
}

async fn a_dead_holder_frees_its_permit(store: Store) {
    let leases = store.leases();
    assert!(leases.acquire("k", "dead", 1, SHORT, at(0)).await.unwrap());
    assert!(leases.acquire("k2", "alive", 1, Duration::from_secs(5), at(0)).await.unwrap());
    assert!(leases.renew("k2", "alive", TTL).await.unwrap());
    assert!(leases.inspect("k2").await.unwrap().0[0].expires_at > Utc::now() + TimeDelta::seconds(50));
    assert!(!leases.renew("k2", "stranger", TTL).await.unwrap());
    assert!(!leases.renew("none", "alive", TTL).await.unwrap());
    tokio::time::sleep(SHORT * 2).await;
    assert!(!leases.renew("k", "dead", TTL).await.unwrap(), "too late");
    assert!(leases.inspect("k").await.unwrap().0.is_empty());
    assert!(leases.acquire("k", "b", 1, TTL, at(1)).await.unwrap());
    assert!(!leases.acquire("k2", "b", 1, TTL, at(1)).await.unwrap());
}

async fn concurrent_callers_never_exceed_the_limit(store: Store) {
    let results = at_once(24, |i| {
        let leases = store.leases();
        async move { leases.acquire("k", &format!("h{i}"), 3, TTL, at(0)).await.unwrap() }.boxed()
    })
    .await;
    let (held, waiting) = store.leases().inspect("k").await.unwrap();
    // Whoever is not among the first of the queue waits, so fewer than 3 may
    // hold a permit after a single round, but never more.
    let acquired = results.iter().filter(|acquired| **acquired).count();
    assert_eq!(acquired, held.len());
    assert!((1..=3).contains(&acquired), "{acquired}");
    assert_eq!(held.len() + waiting.len(), 24);
}

async fn everyone_waiting_gets_a_turn(store: Store) {
    let turns = at_once(8, |i| {
        let leases = store.leases();
        async move {
            let holder = format!("h{i}");
            for _ in 0..500 {
                if leases.acquire("k", &holder, 2, TTL, at(i as i64)).await.unwrap() {
                    let held = leases.inspect("k").await.unwrap().0;
                    leases.release("k", &holder).await.unwrap();
                    return Some(held.len());
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            None
        }
        .boxed()
    })
    .await;
    assert!(turns.iter().all(|held| held.is_some_and(|held| (1..=2).contains(&held))), "{turns:?}");
    assert_eq!(store.leases().inspect("k").await.unwrap(), (vec![], vec![]));
}

async fn a_running_holder_registers_over_the_limit(store: Store) {
    let leases = store.leases();
    assert!(leases.acquire("k", "a", 1, TTL, at(0)).await.unwrap());
    assert!(!leases.acquire("k", "waiting", 1, TTL, at(1)).await.unwrap());
    assert!(!leases.acquire("k", "running", 1, TTL, at(2)).await.unwrap());
    leases.acquire_over("k", "running", SHORT).await.unwrap();
    leases.acquire_over("k", "running", TTL).await.unwrap();
    leases.acquire_over("free", "running", TTL).await.unwrap();
    let (held, waiting) = leases.inspect("k").await.unwrap();
    assert_eq!((holders(&held), holders(&waiting)), (vec!["a", "running"], vec!["waiting"]));
    assert!(held[1].expires_at > Utc::now() + TimeDelta::seconds(50), "asking again renews");
    leases.release("k", "a").await.unwrap();
    assert!(!leases.acquire("k", "waiting", 1, TTL, at(1)).await.unwrap(), "the limit is still used up");
    assert!(leases.renew("k", "running", TTL).await.unwrap());
    leases.release("k", "running").await.unwrap();
    assert!(leases.acquire("k", "waiting", 1, TTL, at(1)).await.unwrap());
    assert_eq!(leases.inspect("free").await.unwrap().0.len(), 1);
}

async fn details_follow_an_entry(store: Store) {
    let leases = store.leases();
    let details = |value: Value| -> Object { value.as_object().unwrap().clone() };
    let started = Utc::now() - TimeDelta::milliseconds(1);
    assert!(leases.acquire("k", "a", 1, TTL, at(0)).await.unwrap());
    assert!(!leases.acquire("k", "b", 1, TTL, at(5)).await.unwrap());
    leases.annotate("k", "a", details(json!({"run_id": "r1"}))).await.unwrap();
    leases.annotate("k", "b", details(json!({"run_id": "r2", "step_id": "s", "visit": 1}))).await.unwrap();
    leases.annotate("k", "b", details(json!({"visit": 2, "a.b": {"$x": null}}))).await.unwrap();
    let expected = details(json!({"run_id": "r2", "step_id": "s", "visit": 2, "a.b": {"$x": null}}));

    let (held, waiting) = leases.inspect_detailed("k").await.unwrap();
    assert_eq!((held[0].lease.holder.as_str(), &held[0].details), ("a", &details(json!({"run_id": "r1"}))));
    assert!(held[0].since >= started && held[0].lease.expires_at > Utc::now());
    let LeaseInfo { lease, since, details: found } = &waiting[0];
    assert_eq!((lease.key.as_str(), lease.holder.as_str(), *since, found), ("k", "b", at(5), &expected));

    leases.release("k", "a").await.unwrap();
    assert!(leases.acquire("k", "b", 1, TTL, at(5)).await.unwrap());
    let (held, waiting) = leases.inspect_detailed("k").await.unwrap();
    assert_eq!((&held[0].details, waiting.len()), (&expected, 0));
    assert!(held[0].since >= started, "since it holds the permit");

    let none = leases.annotate("k", "a", Object::new()).await;
    assert_eq!(none, Err(Error::NotFound("'a' neither holds a lease on 'k' nor waits for one".into())));
    assert!(leases.annotate("none", "a", Object::new()).await.is_err());
    assert!(leases.inspect("none").await.unwrap().0.is_empty());
    let own = leases.annotate("k", "b", details(json!({"expires_at": 1}))).await;
    assert!(matches!(own, Err(Error::Invalid(_))));
}

async fn keys_with_live_entries_are_listed(store: Store) {
    let leases = store.leases();
    for key in ["agent:b", "agent:a", "agentXa", "runner:a"] {
        assert!(leases.acquire(key, "h", 1, TTL, at(0)).await.unwrap());
    }
    assert!(leases.acquire("agent:dead", "h", 1, SHORT, at(0)).await.unwrap());
    assert!(!leases.acquire("agent:queue", "h", 0, TTL, at(0)).await.unwrap());
    assert!(leases.acquire("agent:done", "h", 1, TTL, at(0)).await.unwrap());
    leases.release("agent:done", "h").await.unwrap();
    tokio::time::sleep(SHORT * 2).await;
    assert_eq!(leases.keys("agent:").await.unwrap(), ["agent:a", "agent:b", "agent:queue"]);
    assert_eq!(leases.keys("").await.unwrap().len(), 5);
    assert!(leases.keys("agent.").await.unwrap().is_empty(), "no pattern");
}

async fn releasing_leaves_the_queue_too(store: Store) {
    let leases = store.leases();
    assert!(leases.acquire("k", "a", 1, TTL, at(0)).await.unwrap());
    assert!(!leases.acquire("k", "b", 1, TTL, at(1)).await.unwrap());
    leases.release("k", "b").await.unwrap();
    leases.release("k", "stranger").await.unwrap();
    leases.release("none", "a").await.unwrap();
    let (held, waiting) = leases.inspect("k").await.unwrap();
    assert_eq!((holders(&held), waiting.len()), (vec!["a"], 0));
}

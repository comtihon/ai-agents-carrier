//! `NodeOutcome::Again` beside other branches: races, joins, and the ways a run
//! ends or goes back while one of its steps sleeps.

use std::sync::Arc;
use std::time::Duration;

use carrier_graph::{
    Checkpoint, Checkpointer, Command, Fork, Graph, JoinPolicy, Node, NodeContext, NodeError, NodeKind, NodeOutcome,
    NodeSpec, Progress, State, Token, TokenStatus,
};
use chrono::Utc;
use serde_json::json;

use crate::support::*;

const LONG: Duration = Duration::from_secs(3600);
const SHORT: Duration = Duration::from_millis(10);

/// `f` starts `asleep`, which sleeps for an hour after its first look, and
/// `other`; they meet at the join `j`.
fn beside(other: Arc<dyn Node>) -> Graph {
    let builder = Graph::builder().task("f", count(), fan(&["asleep", "other"]));
    let builder = builder.task("asleep", poll(2, LONG), to("j")).task("other", other, to("j"));
    graph("f", builder.join("j", to("END")))
}

fn token<'c>(checkpoint: &'c Checkpoint, node: &str) -> &'c Token {
    checkpoint.tokens.iter().find(|t| t.node == node).unwrap_or_else(|| panic!("nothing at {node}"))
}

async fn change(b: &Bench, change: impl FnOnce(&mut Checkpoint)) {
    let mut checkpoint = b.checkpoint().await;
    checkpoint.seq += 1;
    change(&mut checkpoint);
    b.store.commit(&checkpoint).await.unwrap();
}

fn wake(checkpoint: &mut Checkpoint, node: &str) {
    let token = checkpoint.tokens.iter_mut().find(|t| t.node == node).unwrap();
    token.status = TokenStatus::Delayed { until: Utc::now() };
}

#[tokio::test]
async fn a_loser_that_sleeps_is_discarded_when_it_arrives() {
    let builder = Graph::builder().task("f", count(), fan(&["quick", "late"])).task("quick", count(), to("w"));
    let builder = builder.task("late", poll(3, SHORT), to("w")).kind("w", NodeKind::FirstWins, to("tail"));
    let b = Bench::new(graph("f", builder.task("tail", count(), to("END"))));
    let state = completed(b.start().await);
    assert_eq!((&state["w"], &state["tail"], &state["late_looks"]), (&json!(1), &json!(1), &json!(3)));
    assert_eq!(b.journal.count("superseded w"), 1);
}

/// The winner sleeps at the fan-in itself: arriving meanwhile is still late,
/// and waking up is no new race.
#[tokio::test]
async fn a_winner_that_sleeps_stays_the_winner() {
    let builder = Graph::builder().task("f", count(), fan(&["quick", "late"])).task("quick", count(), to("w"));
    let w = NodeSpec { kind: NodeKind::FirstWins, ..NodeSpec::task(poll(3, SHORT), to("END")) };
    let b = Bench::new(graph("f", builder.task("late", slow(5), to("w")).node("w", w)));
    let state = completed(b.start().await);
    assert_eq!((&state["w"], &state["w_looks"], &state["late"]), (&json!([1, 1, false]), &json!(3), &json!(1)));
    assert_eq!((b.journal.count("start w 1.1"), b.journal.count("superseded w")), (1, 1));
}

#[tokio::test]
async fn a_join_that_sleeps_runs_once() {
    let builder = Graph::builder().task("f", count(), fan(&["x", "y"])).task("x", count(), to("j"));
    let j = NodeSpec { kind: NodeKind::Join(JoinPolicy::AllSucceed), ..NodeSpec::task(poll(3, SHORT), to("END")) };
    let b = Bench::new(graph("f", builder.task("y", slow(5), to("j")).node("j", j)));
    let state = completed(b.start().await);
    assert_eq!((&state["j"], &state["j_looks"]), (&json!([1, 1, false]), &json!(3)));
}

/// A branch that comes to a join which has begun its work is a visit of its
/// own; it must not swallow what the first one keeps.
#[tokio::test]
async fn a_late_branch_does_not_replace_a_join_that_has_begun() {
    let builder = Graph::builder().task("x", count(), to("j"));
    let j = NodeSpec { kind: NodeKind::Join(JoinPolicy::AllSucceed), ..NodeSpec::task(poll(2, LONG), to("END")) };
    let b = Bench::new(graph("j", builder.node("j", j)));
    b.stopped_after(Command::Start(State::new())).await;
    // As recovered: woken, or cut off while it looked.
    for status in [TokenStatus::Delayed { until: Utc::now() }, TokenStatus::Running] {
        change(&b, |checkpoint| {
            let fork = Fork { id: 100, node: "f".into() };
            let first = Token { id: 1, status: status.clone(), forks: [fork].into(), ..checkpoint.tokens[0].clone() };
            let scratch = None;
            let late = Token { id: 101, status: TokenStatus::Ready, admitted: false, scratch, ..first.clone() };
            checkpoint.next_id = 102;
            checkpoint.tokens = vec![first, late];
        })
        .await;
        let after = b.stopped_after(Command::Recover).await;
        // The first one finished; the late one had its first look.
        assert!(after.state.contains_key("j"), "{status:?}: {after:?}");
        let [late] = &after.tokens[..] else { panic!("{status:?}: {after:?}") };
        assert_eq!((late.id, &late.scratch), (101, &Some(json!({"looks": 1}))), "{status:?}");
    }
}

#[tokio::test]
async fn a_failure_elsewhere_leaves_the_wait_as_it_was() {
    let flaky = step(|ctx: NodeContext| async move {
        if ctx.state.contains_key("fixed") {
            return Ok(bump(&ctx));
        }
        // Not before the other one sleeps.
        tokio::time::sleep(Duration::from_millis(5)).await;
        Err(NodeError::fatal("boom"))
    });
    let b = Bench::new(beside(flaky));
    assert_eq!(failed(b.start().await), "other: boom");
    let before = token(&b.checkpoint().await, "asleep").clone();
    assert!(matches!(before.status, TokenStatus::Delayed { .. }), "{before:?}");

    change(&b, |checkpoint| drop(checkpoint.state.insert("fixed".into(), json!(true)))).await;
    let after = {
        assert!(b.mend().await);
        b.stopped_after(Command::Recover).await
    };
    assert_eq!((token(&after, "asleep"), &after.state["other"]), (&before, &json!(1)));
    change(&b, |checkpoint| wake(checkpoint, "asleep")).await;
    let state = completed(b.run(Command::Recover).await);
    assert_eq!((&state["asleep_looks"], &state["j"]), (&json!(2), &json!(1)));
}

#[tokio::test]
async fn a_step_that_cancels_the_run_ends_the_wait() {
    let gone = step(|_| async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        Err(NodeError::CancelRun("closed".into()))
    });
    let b = Bench::new(beside(gone));
    assert!(matches!(b.start().await, Progress::Cancelled { .. }));
    assert_eq!((b.checkpoint().await.tokens, b.journal.count("sleep asleep")), (vec![], 1));
    assert!(matches!(b.run(Command::Recover).await, Progress::Cancelled { .. }));
}

/// The run is not paused: something in it goes on by itself.
#[tokio::test]
async fn a_run_with_a_sleeping_and_a_suspended_step_goes_on() {
    let b = Bench::new(beside(ask()));
    let stopped = b.stopped_after(Command::Start(State::new())).await;
    assert_eq!(stopped.suspended().count(), 1);
    let resume = Command::Resume { node: "other".into(), value: json!("ok") };
    let resumed = b.stopped_after(resume).await;
    assert_eq!(token(&resumed, "asleep"), token(&stopped, "asleep"));
    change(&b, |checkpoint| wake(checkpoint, "asleep")).await;
    let state = completed(b.run(Command::Recover).await);
    assert_eq!((&state["other"], &state["j"]), (&json!("ok"), &json!(1)));
}

#[tokio::test]
async fn restarting_from_a_step_forgets_the_wait() {
    let once = step(|ctx: NodeContext| async move {
        Ok(match ctx.scratch {
            None if !ctx.state.contains_key("quick") => NodeOutcome::again(LONG, json!("old")),
            scratch => NodeOutcome::set("seen", json!(scratch)),
        })
    });
    let b = Bench::new(graph("a", Graph::builder().task("a", once, to("END"))));
    b.stopped_after(Command::Start(State::new())).await;
    b.store.save_entry(RUN, "a", &State::from_iter([("quick".to_owned(), json!(true))])).await.unwrap();
    let state = b.store.load_entry(RUN, "a").await.unwrap().unwrap();
    let state = completed(b.restart("a", state).await);
    assert_eq!(state["seen"], json!(null));
}

/// Stopping aborts the step that works and keeps the wait of the other.
#[tokio::test]
async fn a_stop_tells_working_and_sleeping_steps_apart() {
    let b = Bench::new(beside(step(|ctx: NodeContext| async move {
        if ctx.recovered {
            return Ok(bump(&ctx));
        }
        std::future::pending().await
    })));
    let stopped = b.stopped_after(Command::Start(State::new())).await;
    let (working, asleep) = (token(&stopped, "other"), token(&stopped, "asleep").clone());
    assert_eq!((&working.status, working.recovered, asleep.recovered), (&TokenStatus::Ready, true, false));
    let after = b.stopped_after(Command::Recover).await;
    assert_eq!((token(&after, "asleep"), &after.state["other"]), (&asleep, &json!(1)));
}

use carrier_chat::{Answer, Author, Event, ItemStatus, SessionState};
use carrier_core::Error;

use crate::support::{asks, begin, inserts, person, world};

fn allow() -> Answer {
    Answer::Permission { answer: "allow".into() }
}

#[tokio::test]
async fn work_goes_on_when_the_last_question_is_answered() {
    let world = world();
    let chat = world.chat().await;
    chat.update_plan(&[begin("Build")], Author::Agent).await.unwrap();
    let connection = chat.connect("c").await.unwrap().number;
    let asked = chat.apply(connection, &[inserts(1, vec![asks("a?"), asks("b?")])]).await.unwrap();
    assert_eq!(asked[0].plan_item.as_deref(), Some("1"));
    let state = || async {
        let now = chat.snapshot().await.unwrap();
        (now.session.session.state, now.plan.items[0].status)
    };

    let wrong = chat.answer(&asked[0].id, &Answer::Permission { answer: "maybe".into() }, &person("anna")).await;
    assert!(matches!(wrong, Err(Error::Invalid(_))));
    chat.answer(&asked[0].id, &allow(), &person("anna")).await.unwrap();
    assert_eq!(state().await, (SessionState::NeedsYou, ItemStatus::NeedsHuman));
    chat.answer(&asked[1].id, &allow(), &person("anna")).await.unwrap();
    assert_eq!(state().await, (SessionState::Working, ItemStatus::InProgress));
    // She sends it again when she never heard that it arrived.
    let repeated = chat.answer(&asked[1].id, &allow(), &person("anna")).await.unwrap();
    assert_eq!(repeated, chat.snapshot().await.unwrap().entries[1]);
    let again = chat.answer(&asked[1].id, &allow(), &person("ben")).await;
    assert!(matches!(again, Err(Error::Conflict(_))));
}

#[tokio::test]
async fn dying_while_answering_leaves_a_question_that_can_be_answered() {
    for writes in 0..3 {
        let world = world();
        let chat = world.chat().await;
        chat.update_plan(&[begin("Build")], Author::Agent).await.unwrap();
        let connection = chat.connect("c").await.unwrap().number;
        let asked = chat.apply(connection, &[inserts(1, vec![asks("a?")])]).await.unwrap().remove(0);
        world.traffic.die_after(writes, false);
        chat.answer(&asked.id, &allow(), &person("anna")).await.unwrap_err();
        world.traffic.revive();
        let chat = world.reopen(&chat).await;
        chat.answer(&asked.id, &allow(), &person("anna")).await.unwrap();
        let now = chat.snapshot().await.unwrap();
        let states = (now.session.session.state, now.plan.items[0].status);
        assert_eq!(states, (SessionState::Working, ItemStatus::InProgress), "died at write {writes}");
    }
}

/// The list of sessions shows goal and progress, which change with the plan.
#[tokio::test]
async fn a_changed_plan_also_makes_the_session_newer() {
    let world = world();
    let chat = world.chat().await;
    let before = chat.snapshot().await.unwrap();
    let goal = carrier_chat::PlanOp::SetGoal { goal: "Start in 1 s".into() };
    chat.update_plan(&[goal, begin("Build")], Author::Agent).await.unwrap();
    let changes = chat.log().after(&before.cursor).await;
    let [(_, plan), (_, session)] = &changes[..] else { panic!("{changes:?}") };
    let (Event::Plan(plan), Event::Session(session)) = (&**plan, &**session) else { panic!("{changes:?}") };
    assert!(session.session.rev > before.session.session.rev);
    assert_eq!((session.goal.as_str(), session.plan_summary.in_progress), ("Start in 1 s", 1));
    assert_eq!(chat.snapshot().await.unwrap().plan, *plan, "what is sent is what is stored");
}

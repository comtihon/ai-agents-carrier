//! Sessions of several people: who sees them, and for whom the agent works.

use std::marker::PhantomData;
use std::time::Duration;

use carrier_chat::{
    AgentChoice, Answer, End, EntryKind, EntryPage, NewChat, Page, Question, Rights, Scope, SessionChange,
    SessionState, StoredSession, Update,
};
use carrier_core::model::{Caller, Document, Permission, Visibility};
use carrier_core::{json, Error, Object, Value};
use carrier_store::Store;
use serde::{Deserialize, Serialize};

use crate::machine::{until, Machine, Process};
use crate::support::{op, world, World};

/// Of the team "red" are anna and ben.
pub fn people() -> Machine {
    let machine = Machine::default();
    machine.joins("anna", "red");
    machine.joins("ben", "red");
    machine.joins("cleo", "blue");
    machine
}

fn to(visibility: Visibility) -> SessionChange {
    SessionChange { visibility: Some(visibility), ..SessionChange::default() }
}

pub async fn share(process: &Process, machine: &Machine, id: &str, visibility: Visibility) {
    process.chats.change(&machine.writer("anna"), id, to(visibility)).await.unwrap();
}

/// A session of anna with the assistant.
pub async fn begun(process: &Process, machine: &Machine, visibility: Visibility) -> String {
    let new = NewChat { visibility: Some(visibility), ..NewChat::default() };
    let made = process.chats.create(&machine.writer("anna"), &op("create"), new).await.unwrap();
    made.session.session.id
}

pub async fn says(process: &Process, machine: &Machine, who: &str, id: &str, text: &str) {
    process.chats.send(&machine.writer(who), id, &op(text), text.into(), false).await.unwrap();
}

/// For whom each prompt was.
fn writers(machine: &Machine) -> Vec<(String, String)> {
    let agent = machine.agent();
    let users = agent.writers.iter().map(|(user, _)| user.clone().unwrap_or_default());
    agent.prompts.iter().cloned().zip(users).collect()
}

fn pair(text: &str, who: &str) -> (String, String) {
    (text.into(), who.into())
}

fn is_missing<T: std::fmt::Debug>(result: &Result<T, Error>) -> bool {
    matches!(result, Err(Error::NotFound(text)) if text.contains("chat session"))
}

async fn notices(process: &Process, id: &str) -> Vec<String> {
    let entries = process.entries(id).await.into_iter();
    entries
        .filter_map(|entry| if let EntryKind::Notice { text, .. } = entry.kind { Some(text) } else { None })
        .collect()
}

pub async fn question(process: &Process, machine: &Machine, id: &str) -> String {
    let questions = vec![Question { question: "Which one?".into(), options: Vec::new() }];
    machine.says(Update::Question { request: json!("q1"), questions });
    process.reaches(id, SessionState::NeedsYou).await;
    process.entries(id).await.pop().unwrap().id
}

pub fn answer(text: &str) -> Answer {
    Answer::Question { answers: vec![text.into()] }
}

/// A session as documents are, whatever is in them.
/// A document of `T` as it is stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound = "")]
struct Raw<T> {
    id: String,
    #[serde(flatten)]
    fields: Object,
    #[serde(skip)]
    of: PhantomData<fn() -> T>,
}

impl<T: Document> Document for Raw<T> {
    const COLLECTION: &'static str = T::COLLECTION;
    const KIND: &'static str = T::KIND;

    fn id(&self) -> &str {
        &self.id
    }
}

/// As carrier stored it before sessions could be shared.
async fn make_old(world: &World, id: &str) {
    let sessions = world.store.repository::<Raw<StoredSession>>();
    let mut session = sessions.get(id).await.unwrap().unwrap();
    for name in ["visibility", "team_id", "owner_name", "has_guests", "guest_drafts"] {
        assert!(session.fields.remove(name).is_some(), "{name}");
    }
    sessions.put(&session).await.unwrap();
    let pages = world.store.repository::<Raw<EntryPage>>();
    let mut page = pages.get(&format!("{id}:1")).await.unwrap().unwrap();
    for entry in page.fields["entries"].as_array_mut().unwrap() {
        entry.as_object_mut().unwrap().remove("author").unwrap();
    }
    pages.put(&page).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_session_that_does_not_say_who_sees_it_is_private() {
    let (world, machine) = (world(), people());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    process.send(&id, "hello", false).await;
    make_old(&world, &id).await;
    let (ben, anna) = (machine.writer("ben"), machine.writer("anna"));
    assert!(is_missing(&process.chats.get(&ben, &id).await));
    assert!(process.chats.list(&ben, Scope::All).await.unwrap().is_empty());

    let shown = json!(process.chats.get(&anna, &id).await.unwrap());
    assert_eq!((&shown["session"]["visibility"], &shown["session"]["team_id"]), (&json!("private"), &Value::Null));
    let anna = json!({ "id": "anna", "name": "Anna" });
    assert_eq!((&shown["session"]["owner"], &shown["entries"][0]["author"]), (&anna, &anna));
}

#[tokio::test(start_paused = true)]
async fn each_visibility_opens_a_session_to_its_people() {
    let (world, machine) = (world(), people());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    let seen_by = async || {
        let mut seen = Vec::new();
        for who in ["anna", "ben", "cleo"] {
            let (shown, listed) = (
                process.chats.get(&machine.writer(who), &id).await,
                process.chats.list(&machine.writer(who), Scope::All).await.unwrap(),
            );
            assert_eq!(shown.is_ok(), listed.len() == 1, "{who}");
            assert!(shown.is_ok() || is_missing(&shown), "{shown:?}");
            seen.extend(shown.is_ok().then_some(who));
        }
        seen
    };
    for (visibility, expected) in [
        (Visibility::Team, &["anna", "ben"][..]),
        (Visibility::Public, &["anna", "ben", "cleo"]),
        (Visibility::Private, &["anna"]),
    ] {
        share(&process, &machine, &id, visibility).await;
        assert_eq!(seen_by().await, expected, "{visibility:?}");
    }
    share(&process, &machine, &id, Visibility::Public).await;
    let count = async |who: &str, scope| process.chats.list(&machine.writer(who), scope).await.unwrap().len();
    assert_eq!((count("anna", Scope::Mine).await, count("anna", Scope::Shared).await), (1, 0));
    assert_eq!((count("ben", Scope::Mine).await, count("ben", Scope::Shared).await), (0, 1));
    // One that nobody signs in to.
    assert!(is_missing(&process.chats.get(&Caller::System, &id).await));
    let public = NewChat { visibility: Some(Visibility::Public), ..NewChat::default() };
    let alone = process.chats.create(&Caller::System, &op("x"), public).await;
    assert!(matches!(alone, Err(Error::Invalid(_))));
}

#[tokio::test(start_paused = true)]
async fn everybody_is_told_what_they_themselves_may_do() {
    let (world, machine) = (world(), people());
    let process = Process::start(&world, &machine);
    let id = process.session().await;
    share(&process, &machine, &id, Visibility::Public).await;
    machine.agent().denied.insert("cleo".into());
    let can = async |caller: &Caller| process.chats.get(caller, &id).await.unwrap().session.can.unwrap();
    let all = Rights { act: true, act_reason: None, note: true, manage: true };
    assert_eq!(can(&machine.writer("anna")).await, all);
    assert_eq!(can(&machine.writer("ben")).await, Rights { manage: false, ..all.clone() });
    let cleo = can(&machine.writer("cleo")).await;
    assert!(!cleo.act && cleo.note && !cleo.manage);
    let why = cleo.act_reason.unwrap();
    assert!(why.ends_with("write notes."), "{why}");
    let Caller::User { subject, .. } = machine.writer("ben") else { unreachable!() };
    let reader = can(&Caller::User { subject, permissions: [Permission::Read].into() }).await;
    assert!(!reader.act && reader.act_reason.is_some() && !reader.note && !reader.manage);

    // And it is so.
    let (ben, cleo) = (machine.writer("ben"), machine.writer("cleo"));
    let refused = [
        process.chats.change(&ben, &id, to(Visibility::Private)).await.err(),
        process
            .chats
            .change(&ben, &id, SessionChange { title: Some("x".into()), ..SessionChange::default() })
            .await
            .err(),
        process.chats.close(&ben, &id).await.err(),
        process.chats.send(&cleo, &id, &op("m"), "go".into(), false).await.err(),
        process.chats.interrupt(&cleo, &id, &op("i")).await.err(),
        process.chats.answer(&cleo, &id, &op("a"), "1-o", answer("x")).await.err(),
    ];
    for (n, error) in refused.iter().enumerate() {
        assert!(matches!(error, Some(Error::Forbidden(_))), "{n}: {error:?}");
    }
    assert!(matches!(&refused[3], Some(Error::Forbidden(said)) if *said == why));
}

#[tokio::test(start_paused = true)]
async fn the_agent_works_for_whoever_wrote_one_turn_for_each_message() {
    let (world, machine) = (world(), people());
    let process = Process::start(&world, &machine);
    let id = begun(&process, &machine, Visibility::Team).await;
    for (who, text) in [("ben", "one"), ("anna", "two"), ("ben", "three")] {
        says(&process, &machine, who, &id, text).await;
    }
    for sent in 1..=3 {
        until(&machine, "prompt", |agent| agent.prompts.len() == sent).await;
        machine.says(Update::Ended(End::Done));
    }
    process.reaches(&id, SessionState::Idle).await;
    assert_eq!(writers(&machine), [pair("one", "ben"), pair("two", "anna"), pair("three", "ben")]);
    assert_eq!(machine.agent().writers[0].1.as_deref(), Some("Ben"));
    let entries = process.chats.entries(&machine.writer("anna"), &id, Page::After(0), 100).await.unwrap();
    assert_eq!(json!(entries[0])["author"], json!({ "id": "ben", "name": "Ben" }));
}

/// On a machine it has files and a shell: it must know whose words it follows.
#[tokio::test(start_paused = true)]
async fn an_agent_on_a_machine_is_told_who_wrote_once_others_do() {
    let (world, machine) = (world(), people());
    let process = Process::start(&world, &machine);
    let agent = Some(AgentChoice { id: "claude".into(), model: None, effort: None });
    let new = NewChat { agent, visibility: Some(Visibility::Team), ..NewChat::default() };
    let made = process.chats.create(&machine.writer("anna"), &op("create"), new).await.unwrap();
    let id = made.session.session.id;
    for (sent, (who, text)) in [("anna", "one"), ("ben", "two"), ("anna", "three")].into_iter().enumerate() {
        says(&process, &machine, who, &id, text).await;
        until(&machine, "prompt", |agent| agent.prompts.len() == sent + 1).await;
        machine.says(Update::Ended(End::Done));
        process.reaches(&id, SessionState::Idle).await;
    }
    let agent = machine.agent();
    let authors: Vec<_> = agent.writers.iter().map(|(_, name)| name.as_deref().unwrap_or_default()).collect();
    assert_eq!((authors, &agent.with_guests[..]), (vec!["Anna", "Ben", "Anna"], &[false, true, true][..]));
}

/// It is a promise to those who write one.
#[tokio::test(start_paused = true)]
async fn a_note_never_reaches_the_agent() {
    let (world, machine) = (world(), people());
    machine.agent().known = Some(Vec::new());
    let first = Process::start(&world, &machine);
    let id = begun(&first, &machine, Visibility::Team).await;
    let ben = machine.writer("ben");
    let note = first.chats.note(&ben, &id, &op("n1"), "between us".into()).await.unwrap();
    assert_eq!((&json!(note)["delivery"], &json!(note)["author"]["id"]), (&json!("note"), &json!("ben")));
    let shown = first.chats.get(&ben, &id).await.unwrap().session.session;
    assert_eq!((shown.title.as_str(), shown.state), ("", SessionState::Idle));
    assert_eq!(first.chats.list(&ben, Scope::All).await.unwrap().len(), 1, "others find it");

    says(&first, &machine, "anna", &id, "go").await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    first.chats.note(&ben, &id, &op("n2"), "while it works".into()).await.unwrap();
    first.stop().await;
    let second = Process::start(&world, &machine);
    tokio::time::sleep(Duration::from_secs(20)).await;
    machine.says(Update::Ended(End::OutOfQuota("no more".into())));
    second.reaches(&id, SessionState::OutOfQuota).await;
    second.chats.note(&ben, &id, &op("n3"), "no quota".into()).await.unwrap();
    second.stop().await;
    // The same again as a message, when nobody remembers the first.
    let world = World { store: Store::memory(), ..world };
    let second = Process::start(&world, &machine);
    second.chats.send(&ben, &id, &op("n3"), "no quota".into(), false).await.unwrap();
    second.reaches(&id, SessionState::OutOfQuota).await;
    says(&second, &machine, "anna", &id, "on").await;
    until(&machine, "next prompt", |agent| agent.prompts.len() > 1).await;
    machine.says(Update::Ended(End::Done));
    second.reaches(&id, SessionState::Idle).await;
    assert_eq!(machine.agent().prompts, ["go", "on"]);

    second.chats.close(&machine.writer("anna"), &id).await.unwrap();
    let late = second.chats.note(&ben, &id, &op("n4"), "late".into()).await;
    assert!(matches!(late, Err(Error::Conflict(_))), "{late:?}");
    let delivered = second.entries(&id).await.iter().filter(|entry| json!(entry)["delivery"] == "note").count();
    assert_eq!(delivered, 3);
}

#[tokio::test(start_paused = true)]
async fn nobody_waits_for_the_message_of_another_one_that_cannot_be_sent() {
    for is_gone in [true, false] {
        let (world, machine) = (world(), people());
        let process = Process::start(&world, &machine);
        let id = begun(&process, &machine, Visibility::Team).await;
        says(&process, &machine, "anna", &id, "one").await;
        until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
        says(&process, &machine, "ben", &id, "two").await;
        says(&process, &machine, "anna", &id, "three").await;
        if is_gone {
            machine.joins("ben", "blue");
        } else {
            machine.agent().capped.insert("ben".into());
        }
        machine.says(Update::Ended(End::Done));
        until(&machine, "next prompt", |agent| agent.prompts.len() == 2).await;
        machine.says(Update::Ended(End::Done));
        process.reaches(&id, SessionState::Idle).await;
        assert_eq!(writers(&machine), [pair("one", "anna"), pair("three", "anna")]);
        let told = notices(&process, &id).await;
        assert!(told.len() == 1 && told[0].starts_with("The message of Ben was not sent"), "{told:?}");
        assert_eq!(json!(process.entries(&id).await[1])["delivery"], "failed");
    }
}

/// What failed for one person does not hold up another.
#[tokio::test(start_paused = true)]
async fn a_failed_turn_holds_up_only_its_own_author() {
    for (next, prompts) in [("ben", 1), ("anna", 2)] {
        let (world, machine) = (world(), people());
        let process = Process::start(&world, &machine);
        let id = begun(&process, &machine, Visibility::Team).await;
        says(&process, &machine, "ben", &id, "one").await;
        until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
        says(&process, &machine, next, &id, "two").await;
        machine.says(Update::Ended(End::OutOfQuota("Ben used it up".into())));
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(machine.agent().prompts.len(), prompts, "{next}");
    }
}

/// Whoever reads along loses the stream with the access, in every process.
#[tokio::test(start_paused = true)]
async fn a_stream_ends_when_its_reader_loses_the_access() {
    type Loss = fn(&Machine);
    let leaves: Loss = |machine| machine.joins("ben", "blue");
    let is_forgotten: Loss = |machine| {
        machine.agent().gone.insert("ben".into());
    };
    let none: Loss = |_| {};
    let ways = [(Some(Visibility::Private), none), (None, leaves), (None, is_forgotten)];
    for (change, loss) in ways {
        let (world, machine) = (world(), people());
        let (here, there) = (Process::start(&world, &machine), Process::start(&world, &machine));
        let id = begun(&here, &machine, Visibility::Team).await;
        let mut streams = Vec::new();
        for (process, who) in [(&here, "ben"), (&there, "ben"), (&here, "anna")] {
            let caller = machine.writer(who);
            let cursor = process.chats.get(&caller, &id).await.unwrap().cursor;
            streams.push(process.chats.watch(&caller, &id, cursor).await.unwrap());
        }
        if let Some(visibility) = change {
            share(&here, &machine, &id, visibility).await;
        }
        loss(&machine);
        says(&here, &machine, "anna", &id, "secret").await;
        let mut anna = streams.pop().unwrap();
        for mut stream in streams {
            let ended = async {
                loop {
                    match stream.next().await {
                        Ok(changes) => assert!(!json!(changes.iter().map(|c| &*c.1).collect::<Vec<_>>())
                            .to_string()
                            .contains("secret")),
                        Err(error) => return error,
                    }
                }
            };
            let error = tokio::time::timeout(Duration::from_secs(5), ended).await.expect("the stream ends");
            assert!(matches!(error, Error::NotFound(_) | Error::Forbidden(_)), "{error:?}");
        }
        assert!(!anna.next().await.unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn nobody_hears_what_is_for_somebody_else() {
    let (world, machine) = (world(), people());
    let process = Process::start(&world, &machine);
    let id = begun(&process, &machine, Visibility::Team).await;
    let mut streams = Vec::new();
    for who in ["anna", "ben"] {
        let caller = machine.writer(who);
        let cursor = process.chats.get(&caller, &id).await.unwrap().cursor;
        let seen = carrier_chat::Seen { pos: 1, plan_rev: 1 };
        process.chats.seen(&caller, &id, &op("seen"), seen).await.unwrap();
        streams.push((who, process.chats.watch(&caller, &id, cursor).await.unwrap()));
    }
    says(&process, &machine, "ben", &id, "draft").await;
    until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
    machine.says(Update::Draft { workflow_id: "flow".into(), data: json!({ "workflow_id": "flow" }) });
    machine.says(Update::Ended(End::Done));
    process.reaches(&id, SessionState::Idle).await;
    for (who, mut stream) in streams {
        let (mut drafts, mut last) = (0, Value::Null);
        while let Ok(changes) = tokio::time::timeout(Duration::from_secs(5), stream.next()).await {
            for event in changes.unwrap().iter().map(|change| json!(*change.1)) {
                drafts += usize::from(event["event"] == "draft");
                if event["event"] == "session" {
                    last = event["data"].clone();
                }
            }
        }
        let (is_ben, mine) = (who == "ben", process.chats.get(&machine.writer(who), &id).await.unwrap());
        assert_eq!(drafts, usize::from(is_ben), "{who}");
        assert_eq!(last["can"]["manage"], !is_ben, "{who}");
        for shown in [&last, &json!(mine.session)] {
            assert_eq!(shown["drafts"], if is_ben { json!(["flow"]) } else { json!([]) }, "{who}");
            assert_eq!(shown["last_seen"].as_object().unwrap().keys().collect::<Vec<_>>(), [who], "{who}");
        }
    }
}

/// Neither at work nor after a restart does anybody go on with the rights of
/// somebody who has none any more.
#[tokio::test(start_paused = true)]
async fn a_turn_ends_when_the_one_it_is_for_loses_the_access() {
    for (is_restart, is_private) in [(false, false), (false, true), (true, false), (true, true)] {
        let (world, machine) = (world(), people());
        let first = Process::start(&world, &machine);
        let id = begun(&first, &machine, Visibility::Team).await;
        says(&first, &machine, "ben", &id, "one").await;
        until(&machine, "prompt", |agent| !agent.prompts.is_empty()).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        let running = if is_restart {
            first.stop().await;
            None
        } else {
            Some(first)
        };
        let other = Process::start(&world, &machine.elsewhere());
        if is_private {
            share(&other, &machine, &id, Visibility::Private).await;
        } else {
            machine.agent().denied.insert("ben".into());
        }
        other.stop().await;
        let process = running.unwrap_or_else(|| Process::start(&world, &machine));
        process.reaches(&id, SessionState::Idle).await;
        let case = format!("is_restart: {is_restart}, is_private: {is_private}");
        assert_eq!(machine.agent().resumed, 0, "{case}");
        until(&machine, "the agent is ended", |agent| agent.connections == [None]).await;
        assert!(notices(&process, &id).await[0].starts_with("This turn was ended"), "{case}");
        says(&process, &machine, "anna", &id, "two").await;
        until(&machine, "next prompt", |agent| agent.prompts.len() == 2).await;
        assert_eq!(writers(&machine)[1], pair("two", "anna"), "{case}");
    }
}

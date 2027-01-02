use super::talk::{Ended, Heard, Said, Subject, Talk, TalkPlace};
use super::*;

/// The fake agent on a connected machine.
struct OnMachine {
    fake: Fake,
    runner: Runner,
}

/// Its machine is away after the first socket.
struct Once(Fake);

#[async_trait]
impl Dial for Once {
    async fn dial(&self, resume: Option<&Resumption>) -> Result<Opened, DialError> {
        match resume {
            Some(_) => Err(DialError::Retry("away".into())),
            None => Dial::dial(&self.0, None).await,
        }
    }
}

#[async_trait]
impl Site for OnMachine {
    async fn machine(&self) -> Result<Option<Runner>> {
        Ok(Some(self.runner.clone()))
    }
    fn acp_agent(&self) -> Option<&str> {
        Some("codex")
    }
    async fn start(&self, _: &Assignment) -> Result<Address> {
        panic!("nothing is started for a conversation")
    }
    fn dial(&self, _: &Address) -> Result<Arc<dyn Dial>> {
        Ok(Arc::new(Once(self.fake.clone())))
    }
    fn audience(&self, _: &Assignment) -> (Binding, String) {
        (Binding::Bearer, "http://carrier".into())
    }
}

fn runner() -> Runner {
    let labels = json!({"workspace": "/w"});
    serde_json::from_value(json!({"id": "m", "name": "box", "secret_hash": "h", "labels": labels})).unwrap()
}

struct Desktop {
    trial: Trial,
    site: OnMachine,
}

async fn desktop(fake: &Fake) -> Desktop {
    let mut trial = trial().await;
    trial.job.task.run_id = "chat-7".into();
    trial.job.options.setup.system_prompt = "Be kind.".into();
    trial.bench.runners.insert(&runner()).await.unwrap();
    Desktop { trial, site: OnMachine { fake: fake.clone(), runner: runner() } }
}

impl Desktop {
    async fn open(&self, earlier: Option<&TalkPlace>) -> Result<(Talk, Vec<String>)> {
        let (bench, job) = (&self.trial.bench, &self.trial.job);
        Session::new(&bench.desk, job, &self.site, Some(runner())).talk(bench.hub.clone(), earlier, "d1".into()).await
    }

    async fn resume(&self, place: TalkPlace, last_seq: u64) -> Result<Talk, DialError> {
        let permissions = PermissionPolicy::new(&["gh".into()], &Object::new());
        let (desk, hub) = (self.trial.bench.desk.clone(), self.trial.bench.hub.clone());
        let about = Subject { desk, hub, runner: runner(), place, permissions };
        Talk::resume(Arc::new(self.site.fake.clone()), about, last_seq).await
    }
}

fn place(talk: &Talk) -> TalkPlace {
    serde_json::from_value(talk.place()).unwrap()
}

/// What is said until the turn ends, with the frames.
async fn turn(talk: &mut Talk) -> (Vec<Heard>, Ended) {
    let mut heard = Vec::new();
    loop {
        match talk.next().await.unwrap() {
            Heard { said: Said::Ended(ended), .. } => return (heard, ended),
            other => heard.push(other),
        }
    }
}

fn texts(heard: &[Heard]) -> Vec<(u64, &str)> {
    fn text(heard: &Heard) -> (u64, &str) {
        match &heard.said {
            Said::Update(update) => (heard.frame, update["content"]["text"].as_str().unwrap()),
            other => panic!("{other:?}"),
        }
    }
    heard.iter().map(text).collect()
}

fn permission(id: u32, title: &str) -> Value {
    let options = json!([{"optionId": "yes", "kind": "allow_once"}, {"optionId": "no", "kind": "reject_once"}]);
    let params = json!({"toolCall": {"title": title}, "options": options});
    json!({"id": id, "method": "session/request_permission", "params": params})
}

#[tokio::test(start_paused = true)]
async fn turns_follow_one_another_in_one_session() {
    let fake = fake([vec![says("a"), says("b"), ended()], vec![says("c"), ended()]]);
    let desktop = desktop(&fake).await;
    let (mut talk, notes) = desktop.open(None).await.unwrap();
    assert_eq!(notes, Vec::<String>::new());
    // launch, initialize, session/new
    assert_eq!(talk.connection(), ("c1".into(), 3));
    assert_eq!((place(&talk).cwd.as_str(), place(&talk).session_id.as_str()), ("/w/chat-7", "s1"));
    talk.prompt("one").await.unwrap();
    let (heard, end) = turn(&mut talk).await;
    assert_eq!((texts(&heard), end), (vec![(4, "a"), (5, "b")], Ended::Done("end_turn".into())));
    talk.prompt("two").await.unwrap();
    assert_eq!(texts(&turn(&mut talk).await.0), [(7, "c")]);
    // Codex reads its instructions nowhere but in its first prompt.
    assert_eq!(fake.prompts(), ["## Your instructions\nBe kind.\n\n## Your task\none", "two"]);

    let scope = place(&talk).scope;
    talk.close().await;
    assert_eq!(fake.methods().last().unwrap(), "_proxy/shutdown");
    assert_eq!(*desktop.trial.bench.grants.revoked.lock().unwrap(), [scope]);
}

#[tokio::test(start_paused = true)]
async fn a_later_agent_goes_on_in_the_session() {
    let fake = fake([vec![says("a"), ended()]]);
    let desktop = desktop(&fake).await;
    let (session_id, cwd, definition) = ("s0".into(), "/w/old".into(), "d1".into());
    let earlier = TalkPlace { session_id, cwd, definition, ..TalkPlace::default() };
    let (mut talk, notes) = desktop.open(Some(&earlier)).await.unwrap();
    assert_eq!(notes, Vec::<String>::new());
    talk.prompt("go on").await.unwrap();
    // The history that is replayed is not heard again, nor the role told.
    assert_eq!(texts(&turn(&mut talk).await.0), [(5, "a")]);
    assert_eq!(fake.prompts(), ["go on"]);
    assert_eq!((place(&talk).cwd.as_str(), place(&talk).session_id.as_str()), ("/w/old", "s0"));
}

#[tokio::test(start_paused = true)]
async fn a_session_that_goes_on_is_told_a_new_role() {
    let fake = fake([vec![ended()]]);
    let desktop = desktop(&fake).await;
    let earlier = TalkPlace { session_id: "s0".into(), definition: "d0".into(), ..TalkPlace::default() };
    let (mut talk, _) = desktop.open(Some(&earlier)).await.unwrap();
    assert_eq!((place(&talk).session_id.as_str(), place(&talk).definition.as_str()), ("s0", "d1"));
    talk.prompt("go on").await.unwrap();
    turn(&mut talk).await;
    assert_eq!(fake.prompts(), ["## Your instructions\nBe kind.\n\n## Your task\ngo on"]);
}

#[tokio::test(start_paused = true)]
async fn a_process_takes_over_a_turn_where_the_last_one_stopped() {
    let mut fake = fake([vec![says("a")]]);
    let desktop1 = desktop(&fake).await;
    let (mut talk, _) = desktop1.open(None).await.unwrap();
    let place = place(&talk);
    talk.prompt("one").await.unwrap();
    assert_eq!(talk.next().await.unwrap().frame, 4);
    drop(talk);

    let mut answer = ended();
    answer["id"] = json!(place.next_id);
    fake.replay = Some(vec![says("b"), answer]);
    let desktop2 = desktop(&fake).await;
    let mut talk = desktop2.resume(place.clone(), 4).await.unwrap();
    let (heard, end) = turn(&mut talk).await;
    assert_eq!((texts(&heard), end), (vec![(5, "b")], Ended::Done("end_turn".into())));
    let resumed = fake.dialled.lock().unwrap().last().unwrap().clone().unwrap();
    assert_eq!((resumed.connection_id.as_str(), resumed.last_seq), ("c1", 4));

    let lost = desktop1.resume(place, 4).await;
    assert!(matches!(lost, Err(DialError::Lost(_))));
}

#[tokio::test(start_paused = true)]
async fn what_the_policy_does_not_settle_is_asked() {
    let asked = vec![permission(50, "gh pr merge"), permission(51, "rm -r build")];
    let fake = Fake { replay: Some(asked), ..fake([]) };
    let desktop = desktop(&fake).await;
    let place = TalkPlace { connection_id: Some("c1".into()), next_id: 4, ..TalkPlace::default() };
    let mut talk = desktop.resume(place, 3).await.unwrap();
    let Said::Notice(refused) = talk.next().await.unwrap().said else { panic!() };
    assert!(refused.contains("gh pr merge"));
    let Heard { frame: 5, said: Said::Ask { id, params } } = talk.next().await.unwrap() else { panic!() };
    assert_eq!((&id, &params["toolCall"]["title"]), (&json!(51), &json!("rm -r build")));
    talk.answer(&id, Some("yes")).await.unwrap();
    talk.answer(&id, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1)).await;
    let heard = fake.heard.lock().unwrap().clone();
    let answers: Vec<_> = heard.iter().filter(|m| m["method"].is_null()).collect();
    let outcomes: Vec<_> = answers.iter().map(|m| (&m["id"], &m["result"]["outcome"])).collect();
    let picked = |id: &str| json!({"outcome": "selected", "optionId": id});
    let expected =
        [(json!(50), picked("no")), (json!(51), picked("yes")), (json!(51), json!({"outcome": "cancelled"}))];
    assert_eq!(outcomes, expected.iter().map(|(id, outcome)| (id, outcome)).collect::<Vec<_>>());
}

#[tokio::test(start_paused = true)]
async fn a_spent_account_is_noted_with_the_machine() {
    let spent = json!({"error": {"code": -32603, "message": "You've hit your usage limit · resets 5pm"}});
    let fake = fake([vec![spent], vec![says("a"), ended()]]);
    let desktop = desktop(&fake).await;
    let (mut talk, _) = desktop.open(None).await.unwrap();
    let limits = || async { desktop.trial.bench.runners.get("m").await.unwrap().unwrap().limits };
    talk.prompt("one").await.unwrap();
    assert!(matches!(turn(&mut talk).await.1, Ended::Exhausted(_)));
    let _ = tokio::time::timeout(Duration::from_secs(1), talk.next()).await;
    assert!(limits().await.contains_key("codex"));
    talk.prompt("two").await.unwrap();
    turn(&mut talk).await;
    assert!(limits().await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_exited_says_nothing_more() {
    let exited = json!({"method": "_proxy/agent_exited", "params": {"code": 137}});
    let refused = json!({"error": {"code": -32603, "message": "agent process has exited"}});
    // Between two turns, and within one.
    for (script, is_done) in [(vec![ended(), exited.clone()], true), (vec![exited.clone(), refused], false)] {
        let fake = fake([script]);
        let desktop = desktop(&fake).await;
        let (mut talk, _) = desktop.open(None).await.unwrap();
        talk.prompt("one").await.unwrap();
        let (mut heard, end) = turn(&mut talk).await;
        assert_eq!(matches!(end, Ended::Done(_)), is_done, "{end:?}");
        while let Some(more) = talk.next().await {
            heard.push(more);
        }
        assert!(matches!(&heard[..], [Heard { said: Said::Notice(text), .. }] if text.contains("137")), "{heard:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_model_changes_between_turns() {
    let fake = choosy("codex-acp", &["small", "big"]);
    let desktop = desktop(&fake).await;
    let (mut talk, _) = desktop.open(None).await.unwrap();
    talk.set_model("big").await.unwrap();
    talk.set_model("big").await.unwrap();
    assert!(matches!(talk.set_model("other").await, Err(Error::Upstream(_))));
    let heard = fake.heard.lock().unwrap().clone();
    let chosen: Vec<_> = heard.iter().filter(|m| m["method"] == "session/set_config_option").collect();
    assert_eq!(chosen.len(), 2);
    assert_eq!((&chosen[0]["params"]["configId"], &chosen[0]["params"]["value"]), (&json!("llm"), &json!("big")));
}

/// `fake`, with `answers` to one of the methods.
fn answering(fake: Fake, method: &'static str, answers: Vec<Value>) -> Fake {
    let others = Arc::clone(&fake.script);
    let script = move |asked: &str, params: &Value| match asked == method {
        true => answers.clone(),
        false => others(asked, params),
    };
    Fake { script: Arc::new(script), ..fake }
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_does_not_answer_refused_nothing() {
    let refused = || vec![json!({"error": {"code": -32602, "message": "no"}})];
    // The machine is gone, and the agent does not answer in time.
    for (answers, is_refusal) in [(refused(), true), (vec![json!(HANGS_UP)], false), (Vec::new(), false)] {
        let is_expected = |error: Error| match is_refusal {
            true => matches!(error, Error::Upstream(_)),
            false => matches!(error, Error::Unavailable(_)),
        };
        let option = "session/set_config_option";
        let between = desktop(&answering(fake([]), option, answers.clone())).await;
        let (mut talk, _) = between.open(None).await.unwrap();
        assert!(is_expected(talk.set_model("big").await.unwrap_err()), "{answers:?}");

        for (input, method) in [
            (json!({"model": "big"}), option),
            (json!({"acp_config_options": {"effort": "high"}}), option),
            (json!({"acp_session_mode": "plan"}), "session/set_mode"),
        ] {
            let mut opening = desktop(&answering(fake([]), method, answers.clone())).await;
            opening.trial.job.task.agent.agent_input = input.as_object().unwrap().clone();
            let error = opening.open(None).await.err().unwrap();
            assert!(is_expected(error), "{input} {answers:?}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn nothing_waits_long_for_a_machine_that_is_away() {
    let fake = fake([vec![says("a"), json!(HANGS_UP)]]);
    let desktop = desktop(&fake).await;
    let (mut talk, _) = desktop.open(None).await.unwrap();
    talk.prompt("one").await.unwrap();
    talk.next().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let began = tokio::time::Instant::now();
    talk.interrupt();
    assert!(matches!(talk.answer(&json!(7), Some("yes")).await, Err(Error::Unavailable(_))));
    assert!(matches!(talk.answer(&json!(7), Some("yes")).await, Err(Error::Unavailable(_))));
    assert!(began.elapsed() < Duration::from_secs(21), "{:?}", began.elapsed());

    let scope = place(&talk).scope;
    let _ = tokio::time::timeout(Duration::from_secs(1), talk.close()).await;
    assert_eq!(*desktop.trial.bench.grants.revoked.lock().unwrap(), [scope], "before the machine is back");
}

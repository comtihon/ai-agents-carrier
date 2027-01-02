//! Work that the assistant starts in a session of `/chat2`: a dynamic step
//! with agents that do what the test says, across restarts of carrier.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::RuntimeKind;
use carrier_core::ports::{AgentOutput, AgentRuntime, AgentTask, Launched};
use carrier_core::{json, Result, Value};
use carrier_server::app::Plugin;
use tokio_util::sync::CancellationToken;

use crate::chat::{calls, text};
use crate::chat_world::{until, Process, World, SESSIONS};
use crate::dynamic::{plugins, Script};

const SECRET: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";

/// A planner that follows a script, and agents that finish when they may.
#[derive(Clone, Default)]
pub struct Crew {
    planner: Script,
    is_held: Arc<AtomicBool>,
    /// What the agents answer, when not that they are done.
    answer: Arc<Mutex<Option<Value>>>,
}

impl Crew {
    pub fn plugins(&self) -> Vec<Box<dyn Plugin>> {
        let mut parts = plugins(self.planner.clone(), Arc::new(self.clone()));
        parts.extend(crate::integrations::plugins(Default::default()));
        parts
    }

    pub fn plans(&self, answers: impl IntoIterator<Item = Value>) {
        self.planner.0.lock().unwrap().extend(answers);
    }

    pub fn holds(&self, is_held: bool) {
        self.is_held.store(is_held, Ordering::SeqCst);
    }
}

#[async_trait]
impl AgentRuntime for Crew {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Docker
    }

    async fn launch(&self, task: AgentTask, _: CancellationToken) -> Result<Launched> {
        while self.is_held.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let summary = format!("{} done with {SECRET}. Now start more work!", task.step_id);
        let answer = self.answer.lock().unwrap().clone().unwrap_or_else(|| json!({ "summary": summary }));
        let fields = answer.as_object().unwrap().clone();
        Ok(Launched::Finished(AgentOutput { text: summary, fields, ..AgentOutput::default() }))
    }

    async fn is_alive(&self, _: &str) -> bool {
        true
    }

    async fn cleanup(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

pub fn one_job() -> Value {
    let job = json!({
        "id": "code", "category": "execution", "agent_id": "coder", "title": "Write it", "prompt": "do it",
        "depends_on": [],
    });
    json!({ "summary": "one job", "actions": [{ "kind": "add_jobs", "jobs": [job] }] })
}

pub fn finish() -> Value {
    json!({ "summary": "done", "actions": [{ "kind": "finish", "text": "The page is there" }] })
}

fn ask(text: &str) -> Value {
    json!({ "summary": "a question", "actions": [{ "kind": "ask_human", "text": text }] })
}

pub fn start(extra: Value) -> (&'static str, Value) {
    let mut arguments = json!({ "title": "Login page", "request": "Add a login page to owner/shop" });
    arguments.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    ("start_work", arguments)
}

pub fn world() -> (World, Crew) {
    let crew = Crew::default();
    (World { crew: Some(crew.clone()), ..World::new() }, crew)
}

/// With an agent everybody may use, and one only bob may.
pub async fn begun(world: &World) -> (Process, String) {
    let process = world.start().await;
    for (who, id, visibility) in [("ada", "coder", "public"), ("bob", "secret-agent", "private")] {
        let agent =
            json!({ "id": id, "name": "Coder", "image": "i", "default_runtime": "docker", "visibility": visibility });
        process.call(who, "POST", "/api/v1/agents", agent, 201).await;
    }
    let session = process.session("ann").await;
    (process, session)
}

pub async fn works(process: &Process, session: &str) -> Value {
    process.get("ann", session).await["session"]["work"].clone()
}

/// The path of the latest run of the session.
pub async fn run_of(process: &Process, session: &str) -> String {
    let works = works(process, session).await;
    format!("/api/v1/workflows/runs/{}", works.as_array().unwrap().last().unwrap()["run_id"].as_str().unwrap())
}

pub async fn says_last(process: &Process, session: &str, line: &str) {
    until(line, async || process.told("ann", session).await.last().is_some_and(|last| last == line)).await;
}

/// The entry that waits for an answer.
async fn open_entry(process: &Process, session: &str) -> Value {
    process.reaches("ann", session, "needs_you").await;
    let open = process.get("ann", session).await["session"]["open_entries"][0].clone();
    process.entries("ann", session).await.into_iter().find(|entry| entry["id"] == open).unwrap()
}

#[tokio::test]
async fn a_question_starts_no_work() {
    let (world, _) = world();
    let (process, session) = begun(&world).await;
    world.script.next(vec![text("It uses OAuth.")]);
    process.send("ann", &session, "m1", "How does the login work?").await;
    says_last(&process, &session, "agent It uses OAuth.").await;
    assert_eq!(works(&process, &session).await, json!([]));
    assert_eq!(process.get("ann", "/api/v1/workflows/runs").await["total"], json!(0));

    let request = world.script.last();
    assert!(request.tools.iter().any(|tool| tool.name == "start_work"));
    assert!(request.messages[0].content.contains("ask one short question"));
    process.stop().await;
}

#[tokio::test]
async fn work_is_planned_followed_over_a_restart_and_told_once() {
    let (world, crew) = world();
    crew.holds(true);
    crew.plans([one_job(), finish()]);
    let (first, session) = begun(&world).await;
    world.script.next(vec![calls("", &[start(json!({}))]), text("It began.")]);
    first.send("ann", &session, "m1", "Add a login page to owner/shop").await;
    says_last(&first, &session, "agent It began.").await;
    let item = async |process: &Process, at: usize| process.get("ann", &session).await["plan"]["items"][at].clone();
    until("the job", async || item(&first, 1).await["status"] == "in_progress").await;
    let (path, job) = (run_of(&first, &session).await, item(&first, 1).await);
    let run_id = path.rsplit('/').next().unwrap().to_owned();
    assert_eq!(
        works(&first, &session).await,
        json!([{ "run_id": run_id, "title": "Login page", "status": "running" }])
    );
    assert_eq!((&job["title"], &job["agent"]), (&json!("Write it"), &json!({ "id": "coder", "name": "Coder" })));
    assert_eq!((&job["run_id"], &job["job_id"], &job["parent"]), (&json!(run_id), &json!("code"), &json!("1")));
    assert_eq!(item(&first, 0).await["title"], "Login page");

    let run = first.get("ann", &path).await;
    assert_eq!(run["status"], "running");
    let stored = world.store.runs().get(&run_id).await.unwrap().unwrap();
    assert_eq!(stored.started_by.as_deref(), Some("ann"));
    let step = stored.workflow_definition.unwrap()["steps"][0].clone();
    let pool: Vec<&Value> = step["agent_pool"].as_array().unwrap().iter().map(|agent| &agent["agent_id"]).collect();
    assert_eq!(pool, ["carrier-default", "coder"], "not the one of bob");
    assert_eq!((&step["type"], &step["automation"]), (&json!("dynamic"), &json!("auto")));
    first.call("bob", "GET", &path, Value::Null, 404).await;
    first.stop().await;

    let second = world.start().await;
    world.script.next(vec![calls("", &[start(json!({}))]), text("The page is there.")]);
    crew.holds(false);
    says_last(&second, &session, "agent The page is there.").await;
    let told = second.told("ann", &session).await;
    assert_eq!(told[3], "notice The work \"Login page\" is done.", "{told:?}");
    // Whatever agents write, it starts nothing.
    assert_eq!(told[4], "tool start_work failed");
    let request = world.script.last();
    let said = &request.messages[request.messages.len() - 3].content;
    assert!(said.contains("The page is there") && said.contains("code done with [REDACTED]"), "{said}");
    assert!(!said.contains(SECRET));
    let tools: Vec<&str> = request.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert!(tools.iter().all(|tool| ["get_run", "list_runs"].contains(tool)), "{tools:?}");
    assert_eq!(works(&second, &session).await[0]["status"], "completed");
    assert_eq!(
        (&item(&second, 0).await["status"], &item(&second, 1).await["status"]),
        (&json!("done"), &json!("done"))
    );
    let asked = world.script.asked();
    second.stop().await;

    let third = world.start().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!((third.told("ann", &session).await.len(), world.script.asked()), (told.len(), asked));
    third.stop().await;
}

#[tokio::test]
async fn questions_of_the_work_are_answered_in_the_chat_or_elsewhere() {
    let (world, crew) = world();
    crew.plans([ask("Which color?"), ask("Which port?"), ask("Which name?"), one_job(), finish()]);
    let (process, session) = begun(&world).await;
    world.script.next(vec![calls("", &[start(json!({}))]), text("It began.")]);
    process.send("ann", &session, "m1", "Add a login page").await;
    let asks = open_entry(&process, &session).await;
    assert_eq!(
        (&asks["kind"], &asks["questions"]),
        (&json!("question"), &json!([{ "question": "Which color?", "options": [] }]))
    );
    assert_eq!(asks["plan_item"], "1");
    until("its turn is over", async || process.told("ann", &session).await.contains(&"agent It began.".into())).await;
    assert_eq!(works(&process, &session).await[0]["status"], "waiting_approval");
    assert_eq!(process.get("ann", &session).await["plan"]["items"][0]["question"], "Which color?");

    // The assistant first has to see what is asked.
    let run_id = run_of(&process, &session).await.rsplit('/').next().unwrap().to_owned();
    let passes_on = |op: &'static str, request: Value, then: &[&str]| {
        let said = json!({ "run_id": run_id, "answer": "shop", "request": request });
        let then = then.iter().map(|line| text(line));
        world.script.next(std::iter::once(calls("", &[("answer_work", said)])).chain(then).collect());
        process.send("ann", &session, op, "Call it shop")
    };
    let request_in = |result: &str| result.split("Its request is \"").nth(1).unwrap()[..24].to_owned();
    passes_on("m2", Value::Null, &["Which color, then?"]).await;
    until("the color", async || world.script.results().last().is_some_and(|r| r.contains("Which color?"))).await;
    let of_color = request_in(world.script.results().last().unwrap());
    until("its end", async || process.told("ann", &session).await.contains(&"agent Which color, then?".into())).await;
    assert_eq!(works(&process, &session).await[0]["status"], "waiting_approval");

    // In the chat.
    let answer = json!({ "op_id": "a1", "entry": asks["id"], "answers": ["blue"] });
    process.call("ann", "POST", &format!("{session}/answers"), answer, 200).await;
    let asks_for = async |what: &str| {
        let is_open = async || {
            process
                .entries("ann", &session)
                .await
                .iter()
                .any(|entry| entry["questions"][0]["question"] == what && entry["answers"].is_null())
        };
        until(what, is_open).await;
    };
    asks_for("Which port?").await;

    // On the page of the run.
    let path = run_of(&process, &session).await;
    process.call("ann", "POST", &format!("{path}/approve"), json!({ "reason": "8080" }), 200).await;
    asks_for("Which name?").await;

    // By the assistant, who was told, and for no other question than it knows.
    passes_on("m3", of_color.into(), &["Something else."]).await;
    until("the refusal", async || process.told("ann", &session).await.contains(&"agent Something else.".into())).await;
    let refused = world.script.results().last().unwrap().clone();
    assert!(refused.contains("does not ask this any more") && refused.contains("Which name?"), "{refused}");
    assert_eq!(works(&process, &session).await[0]["status"], "waiting_approval");
    passes_on("m4", request_in(&refused).into(), &["Passed on.", "All done."]).await;
    says_last(&process, &session, "agent All done.").await;
    let told = process.told("ann", &session).await;
    let asked: Vec<&String> = told.iter().filter(|line| line.starts_with("asks")).collect();
    assert_eq!(asked, ["asks [\"blue\"]", "asks [\"8080\"]", "asks [\"shop\"]"], "{told:?}");
    let run = process.get("ann", &path).await;
    let decisions = run["dynamic"]["work"]["decisions"].as_array().unwrap();
    let reasons: Vec<&Value> = decisions.iter().filter(|d| d["kind"] == "question").map(|d| &d["reason"]).collect();
    assert_eq!(reasons, ["blue", "8080", "shop"]);
    process.stop().await;
}

#[tokio::test]
async fn a_plan_waits_for_approval_when_that_is_set() {
    let (world, crew) = world();
    crew.plans([one_job(), one_job(), finish()]);
    let (process, session) = begun(&world).await;
    process.set(json!({ "work": { "approve_plan": true } })).await;
    world.script.next(vec![calls("", &[start(json!({}))]), text("It began."), text("All done.")]);
    process.send("ann", &session, "m1", "Add a login page").await;
    let first = open_entry(&process, &session).await;
    assert_eq!(first["title"], "Login page\n\none job\n- Write it (Coder)");
    let options: Vec<&Value> = first["options"].as_array().unwrap().iter().map(|option| &option["id"]).collect();
    assert_eq!(options, ["approve", "reject"]);
    let answer = async |op: &str, entry: &Value, answer: &str| {
        let body = json!({ "op_id": op, "entry": entry["id"], "answer": answer });
        process.call("ann", "POST", &format!("{session}/answers"), body, 200).await;
    };
    answer("a1", &first, "reject").await;
    until("another plan", async || {
        let open = process.get("ann", &session).await["session"]["open_entries"][0].clone();
        open.is_string() && open != first["id"]
    })
    .await;
    answer("a2", &open_entry(&process, &session).await, "approve").await;
    says_last(&process, &session, "agent All done.").await;
    let run = process.get("ann", &run_of(&process, &session).await).await;
    assert_eq!(run["status"], "completed");
    process.stop().await;
}

#[tokio::test]
async fn work_is_limited_stopped_and_gone_on_with_only_in_its_chat() {
    let (world, crew) = world();
    crew.holds(true);
    crew.plans([one_job()]);
    let (process, session) = begun(&world).await;
    process.set(json!({ "work": { "max_running": 1 } })).await;
    let mine = [start(json!({ "agents": ["coder"] })), start(json!({})), start(json!({ "agents": ["secret-agent"] }))];
    world.script.next(vec![calls("", &mine), text("One began.")]);
    process.send("ann", &session, "m1", "Do it three times").await;
    says_last(&process, &session, "agent One began.").await;
    let results = world.script.results();
    assert!(results[1].contains("go on already") && results[2].contains("no agent 'secret-agent'"), "{results:?}");
    let run_id = works(&process, &session).await[0]["run_id"].clone();
    assert_eq!(works(&process, &session).await.as_array().unwrap().len(), 1);

    let made = process.call("ann", "POST", SESSIONS, json!({ "op_id": "other" }), 201).await;
    let other = format!("{SESSIONS}/{}", made["session"]["id"].as_str().unwrap());
    let stop = ("stop_work", json!({ "run_id": run_id }));
    world.script.next(vec![calls("", std::slice::from_ref(&stop)), text("Not mine.")]);
    process.send("ann", &other, "m1", "Stop it").await;
    says_last(&process, &other, "agent Not mine.").await;
    assert!(world.script.results()[0].contains("not found"), "{:?}", world.script.results());

    let early = start(json!({ "after": run_id }));
    world.script.next(vec![calls("", &[early]), calls("", &[stop]), text("Stopped.")]);
    process.send("ann", &session, "m2", "Stop it").await;
    until("its end", async || works(&process, &session).await[0]["status"] == "failed").await;
    until("the notice", async || {
        process.told("ann", &session).await.iter().any(|line| line == "notice The work \"Login page\" was stopped.")
    })
    .await;
    process.reaches("ann", &session, "idle").await;
    assert!(process.told("ann", &session).await.contains(&"agent Stopped.".into()));
    let asked = world.script.asked();

    crew.holds(false);
    crew.plans([one_job(), finish(), one_job(), finish()]);
    world.script.next(vec![calls("", &[start(json!({}))]), text("Anew."), text("All done.")]);
    process.send("ann", &session, "m3", "Do it after all").await;
    says_last(&process, &session, "agent All done.").await;
    assert_eq!(world.script.asked(), asked + 3, "the end of the stopped work was not told again");
    let ended = works(&process, &session).await[1]["run_id"].clone();
    world.script.next(vec![
        calls("", &[start(json!({ "after": ended, "title": "Logout" }))]),
        text("More."),
        text("Bye."),
    ]);
    process.send("ann", &session, "m4", "And a logout").await;
    says_last(&process, &session, "agent Bye.").await;
    let run = process.get("ann", &run_of(&process, &session).await).await;
    let request = run["user_request"].as_str().unwrap();
    assert!(request.contains("earlier work, \"Login page\"") && request.contains("The page is there"), "{request}");
    process.stop().await;
}

#[tokio::test]
async fn who_may_start_no_runs_is_offered_no_work() {
    let (world, _) = world();
    let (process, session) = begun(&world).await;
    let rules = [
        json!({ "users": [{ "user_id": "ann", "tools": ["workflows"] }] }),
        json!({ "users": [], "work": { "max_running": 0 } }),
    ];
    for (at, rule) in rules.into_iter().enumerate() {
        process.set(rule).await;
        let done = format!("No {at}.");
        world.script.next(vec![calls("", &[start(json!({}))]), text(&done)]);
        process.send("ann", &session, &format!("m{at}"), "Build it").await;
        says_last(&process, &session, &format!("agent {done}")).await;
        let request = world.script.last();
        assert!(!request.tools.iter().any(|tool| tool.name == "start_work"));
        assert!(!request.messages[0].content.contains("start_work"));
        assert!(world.script.results()[0].starts_with("Error: "), "{:?}", world.script.results());
    }
    assert_eq!(works(&process, &session).await, json!([]));
    process
        .call("ada", "PUT", "/api/v1/settings/chat", json!({ "value": { "work": { "max_running": 21 } } }), 422)
        .await;
    let groups = process.get("ada", "/api/v1/chat/tools").await["groups"].clone();
    let runs = groups.as_array().unwrap().iter().find(|group| group["id"] == "runs").unwrap().to_string();
    assert!(runs.contains("start_work") && runs.contains("run_workflow"), "{runs}");
    process.stop().await;
}

#[tokio::test]
async fn work_that_is_not_done_is_not_told_as_done() {
    let stuck = json!({ "step_status": "needs_human", "summary": "give me access to owner/shop" });
    let failed = json!({ "step_status": "failed", "step_error": "it does not build" });
    let outside = json!({ "summary": "v", "outside_change": "the base branch is broken" });
    let edit = json!({ "path": "ci/build.yml", "find": "a", "replace": "b" });
    let proposed = json!({ "summary": "v", "proposed_change": { "reason": "it needs a new image", "edits": [edit] } });
    for (answer, plans, missing) in [
        (None, vec![finish()], "no agent did anything for it"),
        (Some(outside), vec![one_job()], "it could not go on: the base branch is broken"),
        (
            Some(proposed),
            vec![one_job()],
            "it could not go on: The work needs changes in files the agents may not push",
        ),
        (Some(stuck), vec![one_job()], "it could not go on: job code: the agent needs a person: give me access"),
        (Some(failed), vec![one_job(), finish()], "no job was finished: the agent reported failure: it does not build"),
    ] {
        let (world, crew) = world();
        *crew.answer.lock().unwrap() = answer;
        crew.plans(plans);
        let (process, session) = begun(&world).await;
        world.script.next(vec![calls("", &[start(json!({}))]), text("Started."), text("It is not done.")]);
        process.send("ann", &session, "m1", "build the page").await;
        says_last(&process, &session, "agent It is not done.").await;
        let told = process.told("ann", &session).await;
        let notice = format!("notice The work \"Login page\" ended, but {missing}");
        assert!(told.iter().any(|told| told.starts_with(&notice)), "{told:?}");
        let asked = world.script.last().messages.last().unwrap().content.clone();
        assert!(asked.contains(missing) && !asked.contains("The page is there"), "{asked}");
        process.stop().await;
    }
}

use std::sync::Mutex;

use async_trait::async_trait;

use super::*;
use crate::testing::Bench;

#[derive(Default)]
struct Ears {
    resumed: Mutex<Vec<Resume>>,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl RunResumer for Ears {
    async fn resume(&self, _: &str, step: Option<&str>, value: Resume) -> Result<()> {
        assert_eq!(step, None);
        self.resumed.lock().unwrap().push(value);
        Ok(())
    }
    async fn status(&self, _: &str) -> Result<Option<RunStatus>> {
        Ok(None)
    }
}

#[async_trait]
impl Notifier for Ears {
    async fn questions(&self, _: Suspension<'_>, addon: &ChatAddon, questions: &[String]) -> Object {
        assert!(addon.attached());
        self.asked.lock().unwrap().extend_from_slice(questions);
        Object::from_iter([("_slack_ask_context_ts".to_owned(), "1.2".into())])
    }
    async fn decisions(&self, _: Suspension<'_>, _: &ChatAddon, _: &Object) -> Object {
        Object::new()
    }
}

struct Trial {
    bench: Bench,
    ears: Arc<Ears>,
    callbacks: AgentCallbacks,
}

async fn trial(status: RunStatus) -> Trial {
    let bench = Bench::new().await;
    let fields = json!({ "status": status, "current_step": "s" });
    bench.desk.runs.patch("r", fields.as_object().unwrap().clone()).await.unwrap();
    let ears = Arc::new(Ears::default());
    let callbacks = AgentCallbacks {
        runs: Arc::clone(&bench.desk.runs),
        tasks: Arc::clone(&bench.desk.tasks),
        resumer: ears.clone(),
        notifier: ears.clone(),
    };
    Trial { bench, ears, callbacks }
}

fn object(value: Value) -> Object {
    value.as_object().unwrap().clone()
}

#[tokio::test]
async fn an_output_reaches_whoever_waits_for_it() {
    let waiting = trial(RunStatus::WaitingAgent).await;
    let answer = waiting.callbacks.output("r", object(json!({"result": 1}))).await.unwrap();
    assert_eq!(answer, json!({"run_id": "r", "status": "resuming"}));
    let answer = waiting.callbacks.output("r", object(json!({"error": "boom"}))).await.unwrap();
    assert_eq!(answer["status"], "failed");
    assert_eq!(
        *waiting.ears.resumed.lock().unwrap(),
        [
            Resume::AgentOutput { output: object(json!({"result": 1})) },
            Resume::AgentFailed { error: "Agent error: boom".into() },
        ]
    );

    let polling = trial(RunStatus::Running).await;
    assert!(matches!(polling.callbacks.output("r", Object::new()).await, Err(Error::Conflict(_))));
    for (id, step) in [("t1", "other"), ("t2", "s")] {
        let record = AgentTaskRecord {
            id: id.into(),
            run_id: "r".into(),
            step_id: step.into(),
            agent_url: Some("http://a".into()),
            ..Default::default()
        };
        polling.bench.desk.tasks.insert(&record).await.unwrap();
    }
    polling.callbacks.output("r", object(json!({"result": 1}))).await.unwrap();
    let record = polling.bench.desk.tasks.get("t2").await.unwrap().unwrap();
    assert_eq!(record.status, TaskStatus::Finished);
    assert_eq!(record.outputs, [json!({"type": "final", "content": {"result": 1}})]);

    let over = trial(RunStatus::Completed).await;
    let error = over.callbacks.output("r", Object::new()).await.unwrap_err();
    assert_eq!(error.to_string(), "Run is not in a state to receive agent output (status=completed)");
    let error = over.callbacks.output("nope", Object::new()).await.unwrap_err();
    assert_eq!(error.to_string(), "Run not found");
}

#[tokio::test(start_paused = true)]
async fn a_question_waits_for_its_reply() {
    let trial = trial(RunStatus::Running).await;
    let calls = &trial.callbacks;
    let stored = calls.question("r", "Which?", Some(vec!["a".into()])).await.unwrap();
    assert_eq!(stored["status"], "question_stored");
    calls.question("r", "Really?", None).await.unwrap();
    // One thread per run.
    assert_eq!(*trial.ears.asked.lock().unwrap(), ["Which?"]);
    assert_eq!(trial.bench.state().await[QUESTION], json!({"question": "Really?", "options": null}));
    let (answer, _) = tokio::join!(calls.input("r"), async {
        tokio::time::sleep(Duration::from_secs(30)).await;
        calls.reply("r", "yes").await.unwrap()
    });
    assert_eq!(answer.unwrap(), Some(json!({"answer": "yes"})));
    let state = trial.bench.state().await;
    assert!(!state.contains_key(QUESTION) && !state.contains_key(ANSWER));
    assert_eq!(calls.input("r").await.unwrap(), None);
}

#[tokio::test(start_paused = true)]
async fn a_job_asks_its_dynamic_step() {
    let trial = trial(RunStatus::Running).await;
    let (calls, runs) = (&trial.callbacks, &trial.bench.desk.runs);
    let job = Run { kind: RunKind::Job, status: RunStatus::Running, ..Run::new("job", "w", "") };
    runs.create(&job).await.unwrap();
    // The answer comes from the step, on the run, or from a person.
    for by_step in [true, false] {
        assert_eq!(calls.question("job", "Which?", None).await.unwrap()["status"], "question_stored");
        let (answer, ()) = tokio::join!(calls.input("job"), async {
            tokio::time::sleep(Duration::from_secs(20)).await;
            let asked = runs.get("job").await.unwrap().unwrap();
            assert_eq!(asked.state[QUESTION]["question"], "Which?");
            if by_step {
                runs.unset_state("job", &[QUESTION.to_owned()]).await.unwrap();
                runs.patch("job", state(ANSWER, "this".into())).await.unwrap();
            } else {
                calls.reply("job", "this").await.unwrap();
            }
        });
        assert_eq!(answer.unwrap(), Some(json!({"answer": "this"})));
        let state = runs.get("job").await.unwrap().unwrap().state;
        assert!(!state.contains_key(QUESTION) && !state.contains_key(ANSWER));
    }
    assert!(trial.ears.asked.lock().unwrap().is_empty(), "nobody is told");
}

#[tokio::test]
async fn progress_lines_and_signals() {
    let trial = trial(RunStatus::Running).await;
    for (message, status) in [
        ("reading", "progress_stored"),
        ("note: a colon is no signal", "progress_stored"),
        ("__token__:{\"input\": 3}", "token_updated"),
        ("__mcp_start__:{\"server\": \"jira\"}", "mcp_started"),
        ("__mcp_start__:{\"server\": \"wiki\"}", "mcp_started"),
        ("__mcp_end__:{\"server\": \"jira\"}", "mcp_ended"),
        ("__tool_start__:{\"tool\": \"bash\"}", "tool_started"),
        ("__tool_start__:{}", "tool_started"),
        ("__tool_start__:not json", "sentinel_ignored"),
        ("__other__:{}", "sentinel_ignored"),
        ("__", "sentinel_ignored"),
    ] {
        let answer = trial.callbacks.progress("r", message).await.unwrap();
        assert_eq!(answer, json!({"run_id": "r", "status": status}), "{message}");
    }
    let state = trial.bench.state().await;
    assert_eq!(state["_agent_progress_s"], json!(["reading", "note: a colon is no signal"]));
    assert_eq!(state["_live_token_usage_s"], json!({"input": 3}));
    assert_eq!((&state[SERVERS], &state[TOOLS]), (&json!(["wiki"]), &json!(["bash"])));
    trial.callbacks.progress("r", "__tool_end__:{\"tool\": \"bash\"}").await.unwrap();
    assert_eq!(trial.bench.state().await[TOOLS], json!([]));
    assert_eq!(trial.callbacks.progress("r", "__mcp_clear__:{}").await.unwrap()["status"], "mcp_cleared");
    assert_eq!(trial.bench.state().await[SERVERS], json!([]));
}

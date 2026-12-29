use std::sync::Arc;

use carrier_core::json;

use super::*;
use crate::testing::ScriptedLlm;

const MCP_FAILED: &str = "MCP server github failed to start, so I have no GitHub tools. I couldn't do any of the three steps.\n\nSTEP_STATUS: failed: MCP server github failed to start";

fn policy(mapping: &[(&str, &str)], output_key: Option<&str>, success: Value) -> OutputPolicy {
    OutputPolicy {
        step_id: "s".into(),
        mapping: mapping.iter().map(|(a, b)| ((*a).into(), (*b).into())).collect(),
        output_key: output_key.map(Into::into),
        success: Criteria::parse(Some(&success)).unwrap(),
        fail_criteria: None,
    }
}

async fn read(policy: &OutputPolicy, output: Value) -> Result<Value, Box<Unmet>> {
    let Value::Object(output) = output else { panic!("object expected") };
    match policy.read(output, &json!({"request": "go"}), None).await {
        Ok(Verdict::Done(update)) => Ok(Value::Object(update)),
        Ok(Verdict::Questions(q)) => Ok(json!({ "asks": q })),
        Err(AgentError::Unmet(unmet)) => Err(unmet),
        Err(other) => Err(Box::new(Unmet { reason: other.to_string(), ..Unmet::default() })),
    }
}

#[tokio::test]
async fn outputs_become_state() {
    let key = policy(&[], Some("o"), Value::Null);
    let none = policy(&[], None, Value::Null);
    let mapped = policy(&[("pr_url", "pr"), ("summary", "sum")], None, json!({"required": ["pr_url"]}));
    let usage = json!({"output_tokens": 5});
    for (policy, output, update) in [
        (
            &key,
            json!({"result": "done\nSTEP_STATUS: ok", "token_usage": usage}),
            json!({"o": "done", "_agent_token_usage_s": usage}),
        ),
        (&key, json!({"answer": 42}), json!({"o": 42})),
        (&key, json!({"a": 1, "b": 2}), json!({"o": {"a": 1, "b": 2}})),
        (&none, json!({"a": 1, "b": 2}), json!({"a": 1, "b": 2})),
        (&mapped, json!({"result": "```json\n{\"pr_url\": \"u\", \"step_status\": \"ok\"}\n```"}), json!({"pr": "u"})),
        (&mapped, json!({"result": "pr_url: u\nsummary: s\nSTEP_STATUS: ok"}), json!({"pr": "u", "sum": "s"})),
        (
            &key,
            json!({"result": "x", "workspace": {"uri": "gs://b"}}),
            json!({"o": "x", "_workspace_s": {"uri": "gs://b"}}),
        ),
    ] {
        assert_eq!(read(policy, output.clone()).await, Ok(update), "{output}");
    }
}

#[tokio::test]
async fn failures_name_their_cause_and_keep_the_output() {
    let key = policy(&[], Some("o"), Value::Null);
    let mapped = policy(&[("pr_url", "pr"), ("summary", "sum")], None, Value::Null);
    let pr = policy(&[], Some("o"), json!({"matches": {"result": "github\\.com/.+/pull/\\d+"}}));
    for (policy, output, why) in [
        (&key, json!({"result": MCP_FAILED}), "the agent reported failure: MCP server github failed to start"),
        (&key, json!({"result": "x", "stop_reason": "refusal"}), "stop reason 'refusal'"),
        (&key, json!({"result": "x", "stop_reason": "max_turn_requests"}), "stop reason 'max_turn_requests'"),
        (&key, json!({"result": "(no output)", "token_usage": {"output_tokens": 3}}), "the agent produced no output"),
        (&key, json!({"error": "max iterations"}), "Agent reported error: max iterations"),
        (&mapped, json!({"result": "{\"summary\": \"no\"}"}), "missing required field(s) ['pr_url']"),
        (&mapped, json!({"result": "Jira unavailable"}), "Agent said: Jira unavailable"),
        (&pr, json!({"result": "Done, pushed to main."}), "success_criteria not met"),
    ] {
        let unmet = read(policy, output.clone()).await.unwrap_err();
        assert!(unmet.reason.contains(why), "{output}: {}", unmet.reason);
        assert!(!unmet.needs_human);
    }
    let kept = read(&key, json!({"result": MCP_FAILED})).await.unwrap_err().mapped;
    assert!(kept["o"].as_str().unwrap().starts_with("MCP server github failed"));
    let kept = read(&mapped, json!({"result": "{\"summary\": \"no\"}"})).await.unwrap_err().mapped;
    assert_eq!(Value::Object(kept), json!({"sum": "no"}));
}

#[tokio::test]
async fn needs_human_is_told_apart() {
    let key = policy(&[], Some("o"), Value::Null);
    let unmet =
        read(&key, json!({"result": "Pushed.\nSTEP_STATUS: needs_human: grant Workflows write"})).await.unwrap_err();
    assert!(unmet.needs_human);
    assert_eq!(unmet.message, "[step 's'] the agent needs a person: grant Workflows write");
}

#[tokio::test]
async fn questions_come_before_everything_else() {
    let mapped = policy(&[("plan", "plan")], None, Value::Null);
    let output = json!({"result": "context_sufficient: false\nquestions: [\"Which repo?\"]\nplan: null"});
    assert_eq!(read(&mapped, output).await, Ok(json!({"asks": ["Which repo?"]})));
    // Without questions the step cannot wait for answers.
    assert!(read(&mapped, json!({"context_sufficient": false, "questions": [], "plan": "p"})).await.is_ok());
}

#[tokio::test]
async fn the_judge_can_reject_but_never_blocks() {
    let key = policy(&[], Some("o"), json!("must be right"));
    let output = || Object::from_iter([("result".to_owned(), json!("42"))]);
    let judge = |answer: Result<&str, Error>| Judge {
        llm: Arc::new(ScriptedLlm::new([answer.map(Into::into)])),
        provider: None,
        model: None,
    };
    let task = json!({"request": "go"});

    let failed = key.read(output(), &task, Some(&judge(Ok("DECISION: FAIL\nREASON: wrong")))).await;
    let Err(AgentError::Unmet(unmet)) = failed else { panic!("{failed:?}") };
    assert!(unmet.rejected);
    assert_eq!((unmet.message.as_str(), &unmet.mapped["o"]), ("wrong", &json!("42")));
    assert!(unmet.mapped.contains_key("_judge_token_usage"));

    for answer in [Ok("DECISION: PASS\nREASON: fine"), Err(Error::Exhausted("quota".into())), Ok("hm")] {
        let Ok(Verdict::Done(update)) = key.read(output(), &task, Some(&judge(answer))).await else {
            panic!("rejected")
        };
        assert_eq!(update["o"], "42");
        assert_eq!(update["_meta_llm_result"]["passed"], true);
    }
}

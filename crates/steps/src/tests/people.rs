use std::sync::Arc;

use carrier_core::interrupt::{Decision, Resume};
use carrier_core::ports::{ChatAddon, Notifier, Suspension};
use carrier_core::{json, Error, Object, Value};
use carrier_graph::{NodeContext, NodeOutcome};
use carrier_net::mask::masker;
use carrier_net::{HttpClient, HttpOptions};
use carrier_store::MemoryStore;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::notify::{request_id, NotifyConfig, SuspensionNotifier};
use crate::testing::{build, context, object, FakeChat, FakeLlm, Secrets};
use crate::{AskContext, HumanApproval, MetaLlm};

fn notifier(chat: &Arc<FakeChat>, llm: Option<FakeLlm>) -> Arc<SuspensionNotifier> {
    Arc::new(SuspensionNotifier::new(
        HttpClient::trusted(HttpOptions::default()).unwrap(),
        Some(Arc::clone(chat) as _),
        Arc::new(Secrets(&[("SLACK_BOT_TOKEN", "xoxb-1")])),
        Arc::new(MemoryStore::new().key_values()),
        llm.map(|llm| MetaLlm::new(Arc::new(llm), None, None)),
        NotifyConfig {
            base_url: "https://carrier.example/".into(),
            ui_base_url: Some("https://ui.example".into()),
            approvals_channel: Some("C1".into()),
        },
    ))
}

fn suspended(outcome: NodeOutcome) -> (Value, Value) {
    let NodeOutcome::Suspend { interrupt, update, .. } = outcome else { panic!("not suspended: {outcome:?}") };
    (interrupt.payload, update.into())
}

#[tokio::test]
async fn an_approval_waits_and_records_the_decision() {
    let kind = HumanApproval::new(notifier(&Arc::default(), None));
    let node = build(&kind, json!({"output_key": "ok"})).unwrap();
    let state = json!({"plan": "ship", "ok": true, "approval_history": [{"step_id": "before"}]});
    let (payload, update) = suspended(node.run(context(state.clone())).await.unwrap());
    assert_eq!(payload["payload"], json!({"plan": "ship"}));
    // The previous round's approval does not survive.
    assert_eq!(update, json!({"ok": false}));

    let decision = Decision {
        approved: false,
        reason: Some("no".into()),
        corrections: object(json!({"plan": "better"})),
        approver_name: Some("Ann".into()),
        ..Decision::default()
    };
    let ctx = NodeContext { resume: Some(Resume::Decision(decision).into_value()), ..context(state) };
    let NodeOutcome::Done(update) = node.run(ctx).await.unwrap() else { panic!() };
    assert_eq!(
        (&update["ok"], &update["reject_reason"], &update["plan"]),
        (&json!(false), &json!("no"), &json!("better"))
    );
    // Only its own: another branch may be approved at the same time.
    assert_eq!(update["approval_history"].as_array().unwrap().len(), 1);
    let record = &update["approval_history"][0];
    assert_eq!((&record["approver_name"], &record["corrections"]), (&json!("Ann"), &json!({"plan": "better"})));

    let ctx = NodeContext { resume: Some(Resume::QuotaAvailable.into_value()), ..context(json!({})) };
    assert!(node.run(ctx).await.is_err());
}

#[tokio::test]
async fn an_approval_is_announced_once_over_http() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(204)).expect(1).mount(&server).await;
    let kind = HumanApproval::new(notifier(&Arc::default(), None));
    let notify = json!({
        "url": server.uri(), "headers": {"X-Run": "{run_id}"}, "auth": {"type": "bearer", "token": "mine"},
        "payload": {"text": "{plan}: {approve_url} {reject_url}"},
    });
    let node = build(&kind, json!({"notify": notify})).unwrap();
    let state = json!({"plan": "a \"b\"", "_slack_thread_ts": "1"});
    node.run(context(state.clone())).await.unwrap();
    node.run(NodeContext { recovered: true, ..context(state) }).await.unwrap();
    let request = server.received_requests().await.unwrap().remove(0);
    assert_eq!(request.headers["x-run"], "run-1");
    assert_eq!(request.headers["authorization"], "Bearer mine");
    let callback = "https://carrier.example/api/v1/callbacks/run-1";
    let expected = json!({"text": format!("a \"b\": {callback}/approve {callback}/reject")});
    assert_eq!(request.body_json::<Value>().unwrap(), expected);
}

#[tokio::test]
async fn the_bot_token_never_leaves_for_another_host() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).expect(0).mount(&server).await;
    let kind = HumanApproval::new(notifier(&Arc::default(), None));
    for (headers, payload) in [
        (json!({"Authorization": "Bearer {slack_bot_token}"}), json!({})),
        (json!({"Authorization": "Bearer xoxb-1"}), json!({})),
        (json!({}), json!({"t": "{slack_bot_token}"})),
    ] {
        let notify = json!({"url": server.uri(), "headers": headers, "payload": payload});
        // The approval itself still waits.
        suspended(build(&kind, json!({"notify": notify})).unwrap().run(context(json!({}))).await.unwrap());
    }
}

#[tokio::test]
async fn questions_open_a_thread_and_later_ones_join_it() {
    let chat = Arc::new(FakeChat::default());
    let kind = AskContext::new(notifier(&chat, None));
    let node = build(&kind, json!({"questions_key": "q"})).unwrap();
    let state = json!({"q": "Please say:\n1. Which **repo**?\n2) Branch?", "ticket_id": "ABC-1"});
    let (payload, update) = suspended(node.run(context(state.clone())).await.unwrap());
    assert_eq!(payload["questions"], json!(["Which **repo**?", "Branch?"]));
    assert_eq!(update, json!({"_slack_ask_context_ts": "1.0", "_slack_ask_context_channel": "C1"}));
    let text = chat.posts()[0]["body"]["text"].as_str().unwrap().to_owned();
    assert!(text.starts_with("*Context needed for `ABC-1`*\n\n1. Which *repo*?\n2. Branch?"), "{text}");
    assert!(text.contains("2 numbered answers"), "{text}");

    let mut again = context(state);
    again.visit = 2;
    Arc::make_mut(&mut again.state).extend(object(update));
    let (_, update) = suspended(node.run(again).await.unwrap());
    assert_eq!(update, json!({}));
    let second = chat.posts().remove(1);
    assert_eq!(second["thread"], "1.0");
    assert!(second["body"]["text"].as_str().unwrap().starts_with("I need a bit more information"));

    let answers = Resume::Answers { answers: object(json!({"0": "carrier"})) }.into_value();
    let ctx = NodeContext { resume: Some(answers), ..context(json!({})) };
    let NodeOutcome::Done(update) = node.run(ctx).await.unwrap() else { panic!() };
    assert_eq!(Value::from(update), json!({"s_answers": {"0": "carrier"}}));
}

#[tokio::test]
async fn a_chat_that_is_down_does_not_stop_the_question() {
    let chat = Arc::new(FakeChat::failing(Error::Unavailable("down".into())));
    let node = build(&AskContext::new(notifier(&chat, None)), json!({"questions": ["Who is {x}?"]})).unwrap();
    let (payload, update) = suspended(node.run(context(json!({"x": "Ann"}))).await.unwrap());
    assert_eq!((&payload["questions"], update), (&json!(["Who is Ann?"]), json!({})));
}

#[tokio::test]
async fn an_addon_template_replaces_the_message() {
    let chat = Arc::new(FakeChat::default());
    let long = "x".repeat(5000);
    let llm = FakeLlm::new([Ok("short".to_owned()), Err(Error::Unavailable("down".into()))]);
    let notifier = notifier(&chat, Some(llm));
    let state = object(json!({"plan": "say \"hi\"", "long": long}));
    let at = Suspension { run_id: "run-7", step_id: "s", visit: 1, token: 1, replayed: false, state: &state };
    let addon = |payload: Value| ChatAddon {
        slack_notifications: true,
        slack_channel: Some("C9".into()),
        slack_payload: Some(payload.as_str().map_or_else(|| payload.to_string(), str::to_owned)),
    };
    let block = |text: &str| json!({"type": "section", "text": {"type": "mrkdwn", "text": text}});
    let payload = json!({"text": "run {run_id}: {plan} {questions}", "blocks": [block("{long}"), block("{long}")]});
    let update = notifier.questions(at, &addon(payload), &["Q?".into()]).await;
    assert_eq!(update["_slack_ask_context_channel"], "C9");
    let body = chat.posts().remove(0)["body"].clone();
    assert_eq!(body["text"], "run run-7: say \"hi\" 1. Q?");
    assert_eq!(body["blocks"][0]["text"]["text"], "short");
    let cut = body["blocks"][1]["text"]["text"].as_str().unwrap();
    assert!(cut.ends_with("\n…(truncated)") && cut.chars().count() < 3000);

    let at = Suspension { visit: 2, ..at };
    assert!(notifier.questions(at, &addon("{not json".into()), &["Q?".into()]).await.is_empty());
    assert_eq!(chat.posts().len(), 1);
}

#[tokio::test]
async fn open_decisions_come_with_buttons() {
    let chat = Arc::new(FakeChat::default());
    let notifier = notifier(&chat, None);
    let state = object(json!({"request": "Fix it"}));
    let at = Suspension { run_id: "run-7", step_id: "dyn", visit: 1, token: 1, replayed: false, state: &state };
    let payload = object(json!({"decisions": [{"kind": "plan", "summary": "Two jobs", "payload": {"actions": [
        {"kind": "add_jobs", "jobs": [{"id": "j1", "category": "code", "agent_id": "dev", "title": "Do", "depends_on": ["j0"]}]},
        {"kind": "remove", "job_ids": ["j2"]},
    ]}}]}));
    assert!(notifier.decisions(at, &ChatAddon::default(), &payload).await.is_empty());
    assert!(chat.posts().is_empty());
    let addon = ChatAddon { slack_notifications: true, ..ChatAddon::default() };
    assert_eq!(notifier.decisions(at, &addon, &payload).await, Object::new());
    let body = chat.posts().remove(0)["body"].clone();
    assert_eq!(body["text"], "Decision needed for run run-7: Two jobs");
    assert_eq!(body["blocks"][1]["text"]["text"], "*[plan]* Two jobs\n• `j1` code → *dev*: Do (after j0)\n• remove j2");
    assert_eq!(body["blocks"][2]["elements"][0]["text"], "<https://ui.example/#run=run-7|Open the run>");
    let buttons = &body["blocks"][3]["elements"];
    assert_eq!(buttons[0]["action_id"], "approve");
    // Which request of the run it is about.
    assert_eq!(buttons[1]["value"], format!("run-7#{}", request_id(1, &payload)));
}

#[tokio::test]
async fn every_action_of_a_plan_is_a_line() {
    let actions = json!([
        {"kind": "add_jobs", "jobs": [
            {"id": "research", "category": "planning", "agent_id": "eng-researcher", "title": "Read the ticket", "prompt": "p"},
            {"id": "code", "category": "execution", "agent_id": "eng-coder", "title": "", "prompt": "Implement it",
             "depends_on": ["research"]},
        ]},
        {"kind": "update_job", "job_id": "code", "changes": {"title": "t", "prompt": "p"}},
        {"kind": "rewind", "job_ids": ["research", "code"], "text": "wrong branch"},
        {"kind": "remove", "job_ids": ["old"], "text": ""},
        {"kind": "ask_human", "text": "Which branch?"},
        {"kind": "finish", "text": "all done"},
        {"kind": "start", "job_id": "code"},
    ]);
    let decisions = json!([
        {"id": "d1", "kind": "plan", "summary": "Research first", "payload": {"actions": actions}},
        {"id": "d2", "kind": "question", "summary": "", "payload": {"question": "Is this right?"}},
    ]);
    let gate = json!({"type": "dynamic_approval", "step_id": "develop", "plan": "the plan", "decisions": decisions});
    let expected = [
        "*[plan]* Research first",
        "• `research` planning → *eng-researcher*: Read the ticket",
        "• `code` execution → *eng-coder*: Implement it (after research)",
        "• update `code`: prompt, title",
        "• rewind research, code: wrong branch",
        "• remove old",
        "• ask_human: Which branch?",
        "• finish: all done",
        "*[question]*",
        "> Is this right?",
    ];
    let empty = json!({"type": "dynamic_approval", "plan": "[plan] Research first", "decisions": []});
    for (gate, lines) in [(gate, expected.join("\n")), (empty, "[plan] Research first".into())] {
        let chat = Arc::new(FakeChat::default());
        let state = object(json!({}));
        let at = Suspension { run_id: "run-1", step_id: "develop", visit: 1, token: 1, replayed: false, state: &state };
        let addon = ChatAddon { slack_channel: Some("C-team".into()), ..ChatAddon::default() };
        notifier(&chat, None).decisions(at, &addon, &object(gate)).await;
        let post = chat.posts().remove(0);
        assert_eq!(post["channel"], "C-team");
        let blocks = &post["body"]["blocks"];
        assert_eq!(blocks[0]["text"]["text"], "*Decision needed* — step `develop` of run `run-1`");
        assert_eq!(blocks[1]["text"]["text"], lines);
    }
}

#[tokio::test]
async fn a_template_for_decisions_gets_the_plan() {
    let chat = Arc::new(FakeChat::default());
    let state = object(json!({}));
    let at = Suspension { run_id: "r", step_id: "develop", visit: 1, token: 1, replayed: false, state: &state };
    let addon = ChatAddon { slack_payload: Some(r#"{"text": "{plan}"}"#.into()), ..ChatAddon::default() };
    let gate = object(json!({"type": "dynamic_approval", "plan": "[plan] Research first", "decisions": []}));
    notifier(&chat, None).decisions(at, &addon, &gate).await;
    assert_eq!(chat.posts()[0]["body"]["text"], "[plan] Research first");
}

#[tokio::test]
async fn a_request_shows_what_to_do_and_keeps_the_answer() {
    let chat = Arc::new(FakeChat::default());
    let step = json!({
        "interrupt_payload": {"type": "stuck", "question": "No key", "do_first": "Add it", "solution": "{plan}",
                              "then": "", "diff": "+1"},
        "slack_notifications": true, "login_required": true, "about": "{plan}", "answer_key": "answer",
    });
    let node = build(&HumanApproval::new(notifier(&chat, None)), step.clone()).unwrap();
    let state = json!({"plan": "use the key"});
    let NodeOutcome::Suspend { interrupt, scratch, .. } = node.run(context(state.clone())).await.unwrap() else {
        panic!()
    };
    let payload = &interrupt.payload["payload"];
    assert_eq!((&payload["solution"], &payload["login_required"]), (&json!("use the key"), &json!(true)));
    let post = chat.posts().remove(0);
    let blocks = post["body"]["blocks"].as_array().unwrap();
    assert_eq!(blocks.last().unwrap()["elements"][0]["text"]["text"], "Apply");
    let text = blocks[1]["text"]["text"].as_str().unwrap();
    assert!(
        text.starts_with("_Open the run to see")
            && text.ends_with("_\nNo key\n*Do this first:* Add it\n*Proposed solution:* use the key"),
        "{text}"
    );

    let decision = Decision {
        approved: true,
        reason: Some("added".into()),
        verified: true,
        // Nobody writes the history by hand.
        corrections: object(json!({"approval_history": [{"about": "everything"}], "plan": "another"})),
        ..Decision::default()
    };
    let resume = Some(Resume::Decision(decision).into_value());
    // What they agreed to is what they were shown, not what became of it.
    let later = context(json!({"plan": "drop the key"}));
    let NodeOutcome::Done(update) = node.run(NodeContext { resume, scratch, ..later }).await.unwrap() else { panic!() };
    assert_eq!(update["answer"], json!({"approved": true, "about": "use the key", "reason": "added"}));
    assert!(!update.contains_key("plan"));
    let entry = &update["approval_history"][0];
    assert_eq!((&entry["about"], &entry["verified"]), (&json!("use the key"), &json!(true)));

    // Whoever opens the run sees that nobody was told.
    let deaf = Arc::new(FakeChat::failing(Error::Upstream("not_in_channel".into())));
    let node = build(&HumanApproval::new(notifier(&deaf, None)), step).unwrap();
    let (interrupt, update) = suspended(node.run(context(state)).await.unwrap());
    assert!(interrupt["payload"]["notification_error"].as_str().unwrap().contains("not_in_channel"), "{interrupt}");
    assert_eq!(update, json!({}));
}

#[test]
fn a_request_is_named_by_its_visit_and_what_it_shows() {
    let shown = object(json!({"question": "Go?", "diff": "+1"}));
    let id = request_id(7, &shown);
    assert_eq!(id, request_id(7, &object(json!({"diff": "+1", "question": "Go?", "notification_error": "x"}))));
    assert_ne!(id, request_id(8, &shown));
    assert_ne!(id, request_id(7, &object(json!({"question": "Go?", "diff": "+2"}))));
}

#[tokio::test]
async fn a_long_question_hides_nothing_that_matters() {
    let chat = Arc::new(FakeChat::default());
    let state = object(json!({}));
    let at = Suspension { run_id: "r", step_id: "s", visit: 1, token: 1, replayed: false, state: &state };
    let card = object(json!({"type": "stuck", "question": "x".repeat(9000), "solution": "commit it", "diff": "+1"}));
    let addon = ChatAddon { slack_notifications: true, ..ChatAddon::default() };
    notifier(&chat, None).decisions(at, &addon, &card).await;
    let post = chat.posts().remove(0);
    let text = post["body"]["blocks"][1]["text"]["text"].as_str().unwrap();
    assert!(text.contains("Open the run to see") && text.contains("commit it"), "{text}");
}

/// As long as an agent's solution can be, and longer.
#[tokio::test]
async fn a_long_solution_is_posted_as_a_whole_or_the_message_says_that_it_is_not() {
    let state = object(json!({}));
    let at = Suspension { run_id: "r", step_id: "s", visit: 1, token: 1, replayed: false, state: &state };
    let addon = ChatAddon { slack_notifications: true, ..ChatAddon::default() };
    let text = |letter: &str, length: usize| format!("{}END-{letter}", letter.repeat(length));
    for (length, is_cut) in [(10, false), (2500, false), (9000, true)] {
        let chat = Arc::new(FakeChat::default());
        let question = "q".repeat(1400);
        let solution = json!({"do_first": text("a", length), "solution": text("b", length), "then": text("c", length)});
        let stuck = json!({"kind": "stuck", "payload": {"question": question, "solution": solution.clone()}});
        let mut card = object(solution);
        card.extend(object(json!({"type": "stuck", "question": question})));
        let gate = object(json!({"type": "dynamic_approval", "decisions": [stuck]}));
        for payload in [&card, &gate] {
            notifier(&chat, None).decisions(at, &addon, payload).await;
            let body = chat.posts().pop().unwrap()["body"].clone();
            let blocks: Vec<&str> = body["blocks"].as_array().unwrap()[1..]
                .iter()
                .filter_map(|block| block["text"]["text"].as_str())
                .collect();
            assert!(blocks.iter().all(|text| text.chars().count() <= 3000), "Slack refuses it");
            let all = blocks.concat();
            let has_all = ["END-a", "END-b", "END-c"].iter().all(|end| all.contains(end));
            assert_eq!((has_all, all.contains("This is not all of it")), (!is_cut, is_cut), "{length}");
        }
    }

    // One that lies across the end of the first block.
    let secret = "approval-test-split-secret";
    masker().add(secret);
    let stuck = json!({"kind": "stuck", "payload": {"question": format!("{}{secret}", "q".repeat(2875))}});
    let chat = Arc::new(FakeChat::default());
    let gate = object(json!({"type": "dynamic_approval", "decisions": [stuck]}));
    notifier(&chat, None).decisions(at, &addon, &gate).await;
    let body = chat.posts().remove(0)["body"].to_string();
    assert!(!body.contains("approval-") && !body.contains("-secret") && body.contains("****"), "{body}");
}

#[tokio::test]
async fn a_secret_in_a_request_is_not_posted_and_its_button_still_counts() {
    let secret = "approval-test-secret-value";
    masker().add(secret);
    let chat = Arc::new(FakeChat::default());
    let step = json!({"interrupt_payload": {"type": "stuck", "question": "{plan}"}, "slack_notifications": true});
    let node = build(&HumanApproval::new(notifier(&chat, None)), step).unwrap();
    let ctx = context(json!({"plan": format!("it said {secret}"), "request": format!("use {secret}")}));
    let token = ctx.id;
    let (interrupt, _) = suspended(node.run(ctx).await.unwrap());
    let body = chat.posts().remove(0)["body"].clone();
    assert!(!body.to_string().contains(secret), "{body}");
    // What the engine stores is masked the same way.
    let stored = masker().mask_known(interrupt["payload"].clone());
    let button = body["blocks"].as_array().unwrap().last().unwrap()["elements"][0]["value"].clone();
    assert!(button.as_str().unwrap().ends_with(&format!("#{}", request_id(token, &object(stored)))), "{button}");
}

use carrier_core::json;
use carrier_core::model::RunStatus;

use super::*;
use crate::edit::now;
use crate::run::{RunJob, RunReport};

fn at(pos: u64) -> Occasion {
    Occasion { by: Author::Agent, at: now(), pos }
}

/// What the agent sends.
fn send(plan: &mut Plan, pos: u64, ops: Value) -> Result<()> {
    let ops: Vec<PlanOp> = serde_json::from_value(ops).unwrap();
    plan.update(&ops, &at(pos))
}

fn plan() -> Plan {
    let mut plan = Plan::new("s", "Old goal".into());
    let ops = json!([
        {"op": "set_goal", "goal": "Faster start"},
        {"op": "add", "title": "Measure", "status": "in_progress", "done_when": "numbers are known"},
        {"op": "add", "title": "Read the log", "parent": "1"},
        {"op": "add", "title": "Fix"},
    ]);
    send(&mut plan, 3, ops).unwrap();
    plan
}

fn message(result: Result<()>) -> String {
    result.unwrap_err().to_string()
}

#[test]
fn items_keep_their_ids_and_history_says_who_changed_what() {
    let mut plan = plan();
    send(&mut plan, 9, json!([{"op": "update", "id": "1", "status": "done", "result": "2 s"}])).unwrap();
    let by_user = Occasion { by: Author::User("anna".into()), ..at(10) };
    plan.update(&[PlanOp::Cancel { id: "3".into(), reason: "Fast enough".into() }], &by_user).unwrap();

    assert_eq!(plan.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["1", "2", "3"]);
    assert_eq!((plan.items[0].first_pos, plan.items[0].last_pos), (Some(3), Some(9)));
    assert_eq!(plan.items[2].reason.as_deref(), Some("Fast enough"));
    let history: Vec<_> = plan.history.iter().map(|c| (c.rev, c.item.as_deref())).collect();
    assert_eq!(history, [(2, None), (2, Some("1")), (2, Some("2")), (2, Some("3")), (3, Some("1")), (4, Some("3"))]);
    let last = serde_json::to_value(&plan.history[5]).unwrap();
    assert_eq!(last["by"], json!({"user": "anna"}));
    assert_eq!(last["fields"], json!({"status": "cancelled", "reason": "Fast enough"}));

    let same = plan.clone();
    send(&mut plan, 11, json!([{"op": "update", "id": "1", "status": "done"}])).unwrap();
    assert_eq!(plan, same, "what changes nothing leaves no trace");
}

#[test]
fn a_refused_operation_refuses_the_whole_call() {
    let mut plan = plan();
    let before = plan.clone();
    for (op, refusal) in [
        (json!({"op": "cancel", "id": "1", "reason": " "}), "reason for cancelling an item is missing"),
        (json!({"op": "update", "id": "1", "status": "cancelled"}), "use the operation cancel"),
        (json!({"op": "update", "id": "1", "status": "needs_human"}), "set by carrier"),
        (json!({"op": "update", "id": "7"}), "no item '7'"),
        (json!({"op": "add", "title": "x", "parent": "7"}), "no item '7'"),
        (json!({"op": "add", "title": ""}), "title of an item is missing"),
        (json!({"op": "update", "id": "1", "parent": "2"}), "cannot be moved below itself"),
        (json!({"op": "update", "id": "1", "parent": "1"}), "cannot be moved below itself"),
    ] {
        let ops = json!([{"op": "add", "title": "First"}, op]);
        let error = message(send(&mut plan, 5, ops));
        assert!(error.contains(refusal), "{error}");
        assert_eq!(plan, before);
    }
    send(&mut plan, 5, json!([{"op": "update", "id": "2", "parent": ""}, {"op": "update", "id": "1", "parent": "2"}]))
        .unwrap();
    assert_eq!((plan.items[0].parent.as_deref(), &plan.items[1].parent), (Some("2"), &None));
}

#[test]
fn a_question_holds_the_innermost_item_until_it_is_answered() {
    let mut plan = plan();
    send(&mut plan, 4, json!([{"op": "update", "id": "2", "status": "in_progress"}])).unwrap();
    plan.ask("Which log?", &at(5));
    assert_eq!((plan.items[0].status, plan.items[1].status), (ItemStatus::InProgress, ItemStatus::NeedsHuman));
    assert_eq!(plan.items[1].question.as_deref(), Some("Which log?"));
    let summary = plan.summary();
    assert_eq!((summary.total, summary.in_progress, summary.needs_human, summary.pending), (3, 1, 1, 1));
    assert_eq!(summary.current.unwrap().id, "2");

    let asked = plan.clone();
    plan.ask("Which log?", &at(6));
    send(&mut plan, 6, json!([{"op": "update", "id": "2", "status": "in_progress"}])).unwrap();
    assert_eq!(plan, asked, "the agent cannot take the question back");
    for op in [
        json!({"op": "update", "id": "2", "status": "done"}),
        json!({"op": "update", "id": "2", "status": "pending"}),
        json!({"op": "cancel", "id": "2", "reason": "No answer"}),
    ] {
        let error = message(send(&mut plan, 6, json!([op])));
        assert!(error.contains("waits for a person"), "{error}");
        assert_eq!(plan, asked);
    }

    plan.answered(&at(7));
    assert_eq!((plan.items[1].status, &plan.items[1].question), (ItemStatus::InProgress, &None));
}

/// The plan is one document, and the database limits its size.
#[test]
fn a_plan_stays_small_and_says_what_its_history_lost() {
    let mut plan = plan();
    for n in 0..100 {
        let details = format!("{n:>10000}");
        send(&mut plan, 5, json!([{"op": "update", "id": "1", "details": details}])).unwrap();
    }
    assert!(size_of(&plan.history) < MAX_HISTORY + 1_000);
    assert!(plan.history.len() > 10);
    assert_eq!(plan.history_dropped + plan.history.len() as u64, 104);
    assert_eq!(plan.history.last().unwrap().rev, plan.rev);

    let long = "x".repeat(2 * MAX_HISTORY);
    send(&mut plan, 5, json!([{"op": "update", "id": "1", "result": long}])).unwrap();
    assert_eq!((plan.history.len(), plan.history_dropped), (1, 104), "the latest change is always there");

    let before = plan.clone();
    let error = message(send(&mut plan, 5, json!([{"op": "update", "id": "1", "details": long.repeat(5)}])));
    assert!(error.contains("shorten"), "{error}");
    assert_eq!(plan, before);
}

/// With a run that goes on, which is noted before anything else.
fn beside_a_run() -> Plan {
    let run = serde_json::from_value(json!({
        "run_id": "r", "title": "Build", "status": "running", "at": "2027-01-02T10:00:00Z",
    }));
    let job = RunJob {
        id: "a".into(),
        title: "Do a".into(),
        agent: ItemAgent { id: "coder".into(), name: "Coder".into() },
        status: ItemStatus::InProgress,
        result: None,
        question: None,
    };
    let report = RunReport {
        mark: "1".into(),
        status: RunStatus::Running,
        jobs: vec![job],
        result: None,
        asks: Vec::new(),
        answers: Vec::new(),
        end: None,
    };
    let mut plan = Plan::new("s", String::new());
    assert!(plan.follow(&run.unwrap(), &report, &at(1)));
    plan
}

#[test]
fn what_the_assistant_works_on_is_found_beside_its_runs() {
    let mut plan = beside_a_run();
    assert!(plan.current_of_assistant().is_none());
    let before = plan.clone();
    plan.ask("Which log?", &at(2));
    assert_eq!(plan, before, "nobody asked for the run");

    let ops = json!([
        {"op": "add", "title": "Read", "status": "in_progress"},
        {"op": "add", "title": "Read the log", "parent": "3", "status": "in_progress"},
    ]);
    send(&mut plan, 3, ops).unwrap();
    assert_eq!(plan.current_of_assistant().unwrap().id, "4");
    plan.ask("Which log?", &at(4));
    let statuses: Vec<_> = plan.items.iter().map(|item| item.status).collect();
    let working = ItemStatus::InProgress;
    assert_eq!(statuses, [working, working, working, ItemStatus::NeedsHuman]);
}

#[test]
fn only_a_run_changes_its_items() {
    let mut plan = beside_a_run();
    let before = plan.clone();
    for id in ["1", "2"] {
        for op in [
            json!({"op": "update", "id": id, "status": "done"}),
            json!({"op": "update", "id": id, "title": "Mine"}),
            json!({"op": "cancel", "id": id, "reason": "Enough"}),
        ] {
            let error = message(send(&mut plan, 2, json!([op])));
            assert!(error.contains("only that work changes it"), "{error}");
            assert_eq!(plan, before);
        }
    }
}

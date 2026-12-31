use carrier_core::json;

use super::*;
use crate::edit::now;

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

    plan.answered(&at(7));
    assert_eq!((plan.items[1].status, &plan.items[1].question), (ItemStatus::InProgress, &None));
}

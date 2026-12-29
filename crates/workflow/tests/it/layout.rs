use std::collections::BTreeMap;

use carrier_core::{json, Object, Value};
use carrier_workflow::definition::{apply_layout, layout_positions, Position};

use crate::support::steps;

const X_STEP: i64 = 280;
const Y_STEP: i64 = 110;

fn positions(value: Value) -> BTreeMap<String, Position> {
    let positions = layout_positions(&steps(value));
    let all: Vec<_> = positions.values().collect();
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            assert!((a.0 - b.0).abs() >= 176 || (a.1 - b.1).abs() >= 44, "{positions:?}");
        }
    }
    positions
}

#[test]
fn a_chain_runs_left_to_right_along_its_edges_not_the_array() {
    let pos = positions(json!([
        {"id": "third", "type": "work", "next": "END"},
        {"id": "first", "type": "work", "next": "second"},
        {"id": "second", "type": "work", "next": "third"},
    ]));
    assert_eq!(pos["first"], (40, 40));
    assert_eq!(pos["second"], (40 + X_STEP, 40));
    assert_eq!(pos["third"], (40 + 2 * X_STEP, 40));
    let implicit = positions(json!([{"id": "a", "type": "work"}, {"id": "b", "type": "work"}]));
    assert_eq!(implicit["b"], (40 + X_STEP, 40));
}

#[test]
fn a_fan_out_is_centred_on_its_branches_and_a_join_on_what_arrives() {
    let pos = positions(json!([
        {"id": "fan", "type": "parallel", "targets": ["a", "b", "c"]},
        {"id": "a", "type": "work", "next": "gather"},
        {"id": "b", "type": "work", "next": "gather"},
        {"id": "c", "type": "work", "next": "gather"},
        {"id": "gather", "type": "join", "next": "END"},
    ]));
    let mut ys = [pos["a"].1, pos["b"].1, pos["c"].1];
    ys.sort_unstable();
    assert_eq!(ys, [40, 40 + Y_STEP, 40 + 2 * Y_STEP]);
    assert!(["a", "b", "c"].iter().all(|b| pos[*b].0 == pos["fan"].0 + X_STEP));
    assert_eq!(pos["fan"].1, 40 + Y_STEP);
    assert_eq!(pos["gather"].1, 40 + Y_STEP);
}

#[test]
fn uneven_branches_meet_right_of_the_longest() {
    let pos = positions(json!([
        {"id": "fan", "type": "parallel", "targets": ["long1", "short"]},
        {"id": "long1", "type": "work", "next": "long2"},
        {"id": "long2", "type": "work", "next": "gather"},
        {"id": "short", "type": "work", "next": "gather"},
        {"id": "gather", "type": "join", "next": "END"},
    ]));
    assert_eq!(pos["gather"].0, pos["long2"].0 + X_STEP);
}

#[test]
fn loops_do_not_push_their_target_to_the_right() {
    let pos = positions(json!([
        {"id": "review", "type": "work", "next": "gate"},
        {"id": "gate", "type": "switch", "routes": [{"next": "revise"}, {"next": "publish"}]},
        {"id": "revise", "type": "work", "next": "review"},
        {"id": "publish", "type": "work", "next": "END"},
    ]));
    assert!(pos["review"].0 < pos["gate"].0 && pos["gate"].0 < pos["revise"].0);
    let cycle = positions(json!([{"id": "a", "type": "work", "next": "b"}, {"id": "b", "type": "work", "next": "a"}]));
    assert_eq!(cycle.len(), 2);
    let own = positions(json!([{"id": "a", "type": "switch", "routes": [{"when": "x", "next": "a"}, {"next": "b"}]},
                               {"id": "b", "type": "work"}]));
    assert_eq!(own["b"].0, own["a"].0 + X_STEP);
}

#[test]
fn unconnected_parts_are_stacked() {
    let pos = positions(json!([
        {"id": "cron_a", "type": "cron", "next": "a"},
        {"id": "a", "type": "work", "next": "END"},
        {"id": "cron_b", "type": "cron", "next": "b"},
        {"id": "b", "type": "work", "next": "END"},
    ]));
    assert_eq!(pos["cron_a"], (40, 40));
    assert_eq!(pos["cron_b"], (40, 40 + 2 * Y_STEP));
    assert!(layout_positions(&[]).is_empty());
}

fn laid_out(ui: Value, definition: Value, relayout: bool) -> Value {
    let mut ui: Object = serde_json::from_value(ui).unwrap();
    apply_layout(&mut ui, &steps(definition), relayout);
    Value::Object(ui)
}

#[test]
fn arranged_positions_are_kept_and_new_steps_find_room() {
    let two = json!([{"id": "a", "type": "work"}, {"id": "b", "type": "work"}]);
    let arranged = json!({"nodes": {"a": {"x": 999, "y": -40}, "b": {"x": 1200, "y": -40}}});
    assert_eq!(laid_out(arranged.clone(), two.clone(), false), arranged);
    assert_eq!(
        laid_out(arranged, two, true),
        json!({"nodes": {"a": {"x": 40, "y": 40}, "b": {"x": 40 + X_STEP, "y": 40}}})
    );
    // `c` would be drawn where somebody put `b`.
    let three = json!([{"id": "a", "type": "work"}, {"id": "b", "type": "work"}, {"id": "c", "type": "work"}]);
    let stored = json!({"nodes": {"a": {"x": 40, "y": 40}, "b": {"x": 600, "y": 40}}});
    assert_eq!(laid_out(stored, three, false)["nodes"]["c"], json!({"x": 600, "y": 40 + Y_STEP}));
}

#[test]
fn stale_positions_go_and_the_rest_of_ui_stays() {
    let ui = json!({
        "nodes": {"a": {"x": 40, "y": 40}, "deleted": {"x": 320, "y": 40}},
        "edges": {"a:b": {"waypoints": [{"x": 1, "y": 2}]}},
    });
    let expected = json!({"nodes": {"a": {"x": 40, "y": 40}}, "edges": ui["edges"]});
    assert_eq!(laid_out(ui.clone(), json!([{"id": "a", "type": "work"}]), false), expected);
    assert_eq!(laid_out(ui.clone(), json!([]), false), json!({"edges": ui["edges"]}));
}

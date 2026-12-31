//! The shipped workflows of gbrain do everything gbrain leaves to carrier.
//! Its lists are repeated here: a phase that no workflow runs would never run,
//! without an error anywhere. Update them when gbrain adds one.

use std::collections::BTreeSet;
use std::path::Path;

use carrier_core::step::Step;
use carrier_core::Value;
use carrier_workflow::packs::Pack;

/// The maintenance cycle in its order (`src/core/cycle.ts`, `ALL_PHASES`).
const CYCLE: [&str; 34] = [
    "lint",
    "backlinks",
    "sync",
    "fence_repair",
    "content_repair",
    "unindexed_files",
    "synthesize",
    "extract",
    "extract_facts",
    "extract_atoms",
    "resolve_symbol_edges",
    "patterns",
    "synthesize_concepts",
    "recompute_emotional_weight",
    "consolidate",
    "propose_takes",
    "grade_takes",
    "calibration_profile",
    "edge_contradictions",
    "claim_conflicts",
    "synthesize_people",
    "drift",
    "standing_questions",
    "ideas",
    "chronicle",
    "facts_drain",
    "conversation_facts_backfill",
    "enrich_thin",
    "skillopt",
    "embed",
    "orphans",
    "learning_derive",
    "purge",
    "bookkeeping_gc",
];
/// Those an agent does, after `plan_maintenance`.
const AGENTIC: [&str; 4] = ["synthesize", "patterns", "drift", "enrich_thin"];
/// Outside the cycle (`src/core/executor/external/maintenance.ts`).
const DRAIN: &str = "ingest";
/// What gbrain reports work with (`src/core/executor/types.ts`, `WORK_SIGNAL_TYPES`).
const SIGNALS: [&str; 5] = ["source_changed", "ingest_received", "github_webhook", "facts_pending", "embed_backlog"];

fn pack() -> Pack {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../graphs/integrations/gbrain");
    Pack::load(&root, "gbrain").unwrap()
}

/// `read` of every step of this type.
fn all<'a>(pack: &'a Pack, kind: &str, read: impl Fn(&'a Step) -> Option<&'a Value>) -> Vec<&'a str> {
    let steps = pack.workflows.iter().flat_map(|workflow| &workflow.definition.steps);
    let values = steps.filter(|step| step.kind == kind).filter_map(read);
    values
        .flat_map(|value| value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice))
        .filter_map(Value::as_str)
        .collect()
}

#[test]
fn every_phase_and_every_signal_has_a_workflow() {
    let pack = pack();
    let run: BTreeSet<_> = all(&pack, "gbrain_maintenance", |step| step.config.get("phase")).into_iter().collect();
    let inline = CYCLE.into_iter().filter(|phase| !AGENTIC.contains(phase)).chain([DRAIN]);
    assert_eq!(run, inline.collect());
    let planned = all(&pack, "gbrain_call", |step| {
        let plans = step.config.get("operation").is_some_and(|operation| operation == "plan_maintenance");
        plans.then(|| &step.config["arguments"]["phase"])
    });
    assert_eq!(planned.into_iter().collect::<BTreeSet<_>>(), AGENTIC.into_iter().collect());
    let handled = all(&pack, "gbrain_events", |step| step.config.get("types"));
    assert_eq!(handled.into_iter().collect::<BTreeSet<_>>(), SIGNALS.into_iter().collect());
}

#[test]
fn the_daily_passes_keep_the_order_of_the_cycle_and_go_on_after_a_failure() {
    let pack = pack();
    for key in ["daily-maintenance", "server-maintenance"] {
        let workflow = pack.workflows.iter().find(|workflow| workflow.default_key == key).unwrap();
        let steps: Vec<&Step> =
            workflow.definition.steps.iter().filter(|step| step.kind == "gbrain_maintenance").collect();
        let phases: Vec<&str> = steps.iter().filter_map(|step| step.config["phase"].as_str()).collect();
        let ordered: Vec<&str> = CYCLE.into_iter().filter(|phase| phases.contains(phase)).collect();
        assert_eq!(phases, ordered, "{key}");
        assert!(steps.iter().all(|step| step.config.get("ignore_errors") == Some(&Value::Bool(true))), "{key}");
    }
}

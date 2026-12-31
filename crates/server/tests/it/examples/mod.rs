//! The workflows and data sources of `examples/` as they are, with the real
//! program around them. What lies outside carrier is played: every request
//! goes to a server on this machine, under the address the example names, and
//! agents answer at once.
//!
//! They run on Linux on x86_64 only, like the sandbox their scripts need.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod daily_digest;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod failed_build_fix;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod jira_ticket_to_pr;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod parallel_triage;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod sentry_autofix;
#[cfg_attr(not(all(target_os = "linux", target_arch = "x86_64")), allow(dead_code))]
mod world;

use std::collections::BTreeSet;

use carrier_core::model::WorkflowDefinition;

use self::world::{files, World};

#[tokio::test]
async fn every_example_can_be_saved() {
    let world = World::new().await;
    let workflows = files("workflows");
    assert!(workflows.len() >= 6 && !files("datasources").is_empty(), "{workflows:?}");
    let names: BTreeSet<&str> = workflows.iter().map(|(name, _, _)| name.as_str()).collect();
    for (name, text, definition) in &workflows {
        assert!(text.is_ascii(), "{name} must stay ASCII");
        assert!(text.starts_with('#'), "{name} starts with what it does and needs");
        assert_eq!(definition["id"], name.as_str(), "the id is the name of the file");
        for child in definition["steps"].as_array().unwrap().iter().filter(|step| step["type"] == "workflow") {
            assert!(names.contains(child["workflow_id"].as_str().unwrap()), "{name}: {child} is not an example");
        }
        // Saving has compiled it. This is what the `check` command looks for.
        let services = &world.api.app.services;
        let stored: WorkflowDefinition = services.stored_workflows.get(name).await.unwrap().unwrap();
        let problems = services.definitions.problems(&stored).await;
        assert!(problems.is_empty(), "{name}: {problems:?}");
    }
}

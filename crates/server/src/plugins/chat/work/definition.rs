//! The workflow that runs the work a user starts in the chat.

use carrier_core::model::{AgentDefinition, Caller, WorkflowDefinition};
use carrier_core::{json, Error, Result, Value};
use carrier_net::jws::sha256;

/// Its one step.
pub const STEP: &str = "work";

const ID: &str = "chat-work";
/// Jobs one agent may have at once; its own limits hold as well.
const INSTANCES: u32 = 4;

const INSTRUCTIONS: &str =
    "The request comes from a chat. Whoever wrote it reads your summary when you finish: say what \
    came of it and where it is, such as the link of a pull request. For a small task plan a single job.";

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Each user has one of their own, so that nobody else sees what is asked in
/// it. It is written anew with every work.
fn id_of(caller: &Caller) -> String {
    match caller.subject() {
        Some(subject) => format!("{ID}-{}", hex(&sha256(&subject.id)[..8])),
        None => ID.to_owned(),
    }
}

pub fn is_its_workflow(id: &str) -> bool {
    id.strip_prefix(ID).is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

/// The agents for a work out of `all` the user may use: those `wanted`, by id or
/// name, or each that is there.
pub fn pool(all: &[AgentDefinition], wanted: &[String]) -> Result<Vec<String>> {
    if wanted.is_empty() {
        return Ok(all.iter().map(|agent| agent.id.clone()).collect());
    }
    let mut pool: Vec<String> = Vec::new();
    for name in wanted {
        let name = name.trim();
        let is_it = |agent: &&AgentDefinition| agent.id == name || agent.name.eq_ignore_ascii_case(name);
        let Some(agent) = all.iter().find(is_it) else {
            let known: Vec<&str> = all.iter().map(|agent| agent.id.as_str()).collect();
            return Err(Error::Invalid(format!("there is no agent '{name}'; there are: {}", known.join(", "))));
        };
        if !pool.contains(&agent.id) {
            pool.push(agent.id.clone());
        }
    }
    Ok(pool)
}

pub fn workflow(
    caller: &Caller,
    title: &str,
    pool: &[String],
    repositories: &[String],
    waits_for_approval: bool,
) -> Result<WorkflowDefinition> {
    // What has braces would be a template.
    let is_plain =
        |text: &str| !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    let is_repository =
        |name: &&String| name.split_once('/').is_some_and(|(owner, name)| is_plain(owner) && is_plain(name));
    if let Some(wrong) = repositories.iter().find(|name| !is_repository(name)) {
        return Err(Error::Invalid(format!("'{wrong}' is not a repository: write owner/name")));
    }
    let pool: Value = pool.iter().map(|id| json!({ "agent_id": id, "max_instances": INSTANCES })).collect();
    let definition = json!({
        "id": id_of(caller),
        "name": "Chat work",
        "description": "Runs the work you start in the chat. Carrier writes it anew each time.",
        "steps": [{
            "id": STEP,
            "type": "dynamic",
            "name": title,
            "output_key": STEP,
            "agent_pool": pool,
            // Carrier's own agent, for users who have none.
            "default_agent": pool.as_array().is_none_or(Vec::is_empty),
            "automation": if waits_for_approval { "plan" } else { "auto" },
            "github_repositories": repositories,
            "dispatcher_instructions": INSTRUCTIONS,
        }],
    });
    serde_json::from_value(definition).map_err(Error::internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_are_found_by_id_or_name_and_others_refused() {
        let agent = |id: &str, name: &str| {
            serde_json::from_value::<AgentDefinition>(json!({ "id": id, "name": name })).unwrap()
        };
        let all = [agent("a", "Coder"), agent("b", "Tester")];
        let pool = |names: &[&str]| pool(&all, &names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>());
        assert_eq!(pool(&[]).unwrap(), ["a", "b"]);
        assert_eq!(pool(&["coder", "a", "b"]).unwrap(), ["a", "b"]);
        assert!(pool(&["c"]).unwrap_err().to_string().contains("there are: a, b"));
    }

    #[test]
    fn repositories_are_names_and_no_templates() {
        let made = |name: &str| workflow(&Caller::System, "Title", &[], &[name.to_owned()], false);
        assert!(made("owner/my.shop-1").is_ok());
        for name in ["", "shop", "owner/", "a/b/c", "{state.owner}/shop"] {
            assert!(made(name).is_err(), "{name}");
        }
    }

    #[test]
    fn only_its_own_workflows_are_its() {
        assert!(is_its_workflow(&id_of(&Caller::System)) && is_its_workflow("chat-work-0011223344556677"));
        assert!(!is_its_workflow("chat-workshop") && !is_its_workflow("other"));
    }
}

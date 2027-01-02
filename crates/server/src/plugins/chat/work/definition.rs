//! The workflow that runs the work a user starts in the chat.

use carrier_core::model::{AgentDefinition, Caller, WorkflowDefinition, CHAT_ORIGIN, CHAT_WORK};
use carrier_core::step::Step;
use carrier_core::{json, Error, Result, Value};
use carrier_net::jws::sha256;

/// Its one step.
pub const STEP: &str = "work";

/// Jobs one agent may have at once; its own limits hold as well.
const INSTANCES: u32 = 4;

const INSTRUCTIONS: &str =
    "The request comes from a chat. Whoever wrote it reads your summary when you finish: say what \
    came of it and where it is, such as the link of a pull request. For a small task plan a single job.";

/// Added when no repository was named.
const ONLY_READS: &str =
    " No repository was named for it, so the access to git hosts that carrier gives the agents is read-only. Plan no \
    job that pushes, opens a pull request or comments there. If the task cannot be done without, say which \
    repository has to be named.";

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// What the runs of a user's work belong to. Each has one of their own, since
/// whoever sees a workflow sees its runs. It says nothing about any work, is
/// always the same and cannot be changed: a run brings its own steps.
pub fn place(caller: &Caller) -> Result<WorkflowDefinition> {
    let id = match caller.subject() {
        Some(subject) => format!("{CHAT_WORK}-{}", hex(&sha256(&subject.id)[..8])),
        None => CHAT_WORK.to_owned(),
    };
    let definition = json!({
        "id": id,
        "name": "Chat work",
        "description": "Has the runs of the work you start in the chat. Carrier keeps it for you; it cannot be changed \
                        or shared.",
        "readonly": true,
        "managed_by": CHAT_ORIGIN,
        "steps": [{ "id": STEP, "type": "dynamic", "name": "Work", "output_key": STEP, "default_agent": true,
                    "github_read_only": true }],
    });
    serde_json::from_value(definition).map_err(Error::internal)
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

/// The steps of the run that does one work. Without `repositories` its agents
/// can only read on git hosts: to a `dynamic` step an empty list alone means
/// whatever the GitHub App reaches.
pub fn steps(
    caller: &Caller,
    title: &str,
    pool: &[String],
    repositories: &[String],
    waits_for_approval: bool,
) -> Result<Vec<Step>> {
    // What has braces would be a template.
    let is_plain =
        |text: &str| !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    let is_repository =
        |name: &&String| name.split_once('/').is_some_and(|(owner, name)| is_plain(owner) && is_plain(name));
    let named = repositories.iter().map(|name| name.trim().to_owned()).filter(|name| !name.is_empty());
    let repositories: Vec<String> = named.collect();
    if let Some(wrong) = repositories.iter().find(|name| !is_repository(name)) {
        return Err(Error::Invalid(format!("'{wrong}' is not a repository: write owner/name")));
    }
    let instructions = format!("{INSTRUCTIONS}{}", if repositories.is_empty() { ONLY_READS } else { "" });
    let pool: Value = pool.iter().map(|id| json!({ "agent_id": id, "max_instances": INSTANCES })).collect();
    let steps = json!([{
        "id": STEP,
        "type": "dynamic",
        "name": title,
        "output_key": STEP,
        "agent_pool": pool,
        // Carrier's own agent, for users who have none.
        "default_agent": pool.as_array().is_none_or(Vec::is_empty),
        "automation": if waits_for_approval { "plan" } else { "auto" },
        // The assistant knows the run, and with it the link that approves
        // without a login. Without authentication nobody could approve.
        "login_required": matches!(caller, Caller::User { .. }),
        "github_repositories": repositories,
        "github_read_only": repositories.is_empty(),
        "dispatcher_instructions": instructions,
    }]);
    serde_json::from_value(steps).map_err(Error::internal)
}

#[cfg(test)]
mod tests {
    use carrier_core::model::Owned;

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
        let made = |name: &str| steps(&Caller::System, "Title", &[], &[name.to_owned()], false);
        assert!(made("owner/my.shop-1").is_ok());
        for name in ["shop", "owner/", "a/b/c", "{state.owner}/shop"] {
            assert!(made(name).is_err(), "{name}");
        }
    }

    #[test]
    fn work_without_a_repository_only_reads() {
        let step = |names: &[&str]| {
            let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
            json!(steps(&Caller::System, "Title", &[], &names, false).unwrap())[0].clone()
        };
        for none in [&[][..], &[""], &[" ", "\n"]] {
            let step = step(none);
            assert_eq!((&step["github_read_only"], &step["github_repositories"]), (&json!(true), &json!([])));
            assert!(step["dispatcher_instructions"].as_str().unwrap().contains("read-only"));
        }
        let step = step(&["", " owner/shop "]);
        assert_eq!((&step["github_read_only"], &step["github_repositories"]), (&json!(false), &json!(["owner/shop"])));
        assert!(!step["dispatcher_instructions"].as_str().unwrap().contains("read-only"));
        assert_eq!(json!(place(&Caller::System).unwrap().steps)[0]["github_read_only"], true);
    }

    #[test]
    fn its_place_is_one_nobody_else_can_make() {
        let place = place(&Caller::System).unwrap();
        assert!(place.is_chat_work() && place.check_new_id().is_err());
    }
}

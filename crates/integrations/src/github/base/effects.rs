//! Whether running a workflow of the base branch again could do more than tell
//! what its checks say. In doubt it could.

use std::collections::BTreeSet;

use carrier_core::Value;

use crate::github::api::{Installation, Repo};
use crate::github::sync::Tree;
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

const DIR: &str = ".github/workflows/";
/// Permissions that change nothing but what GitHub shows about a commit.
const HARMLESS: [&str; 3] = ["checks", "statuses", "security-events"];
/// Where a job reads what started it, in lower case.
const ORIGIN: [&str; 13] = [
    "github.event",
    "github.ref",
    "github.base_ref",
    "github.head_ref",
    "github[",
    "tojson(github)",
    "github_event",
    "github_ref",
    "github_base_ref",
    "github_head_ref",
    // The same in a script of `actions/github-script`.
    "context.eventname",
    "context.ref",
    "context.payload",
];

/// The files of a commit.
struct Files<'a> {
    client: &'a Installation,
    repo: &'a Repo,
    tree: Tree,
}

impl<'a> Files<'a> {
    async fn of(client: &'a Installation, repo: &'a Repo, commit: &str) -> ApiResult<Option<Self>> {
        Ok(client.tree(repo, commit).await?.map(|(_, tree)| Self { client, repo, tree }))
    }

    async fn read(&self, path: &str) -> ApiResult<Option<String>> {
        match self.tree.get(path).filter(|entry| entry.is_file()) {
            Some(entry) => self.client.file_text(self.repo, &entry.sha).await,
            None => Ok(None),
        }
    }

    /// The file behind a local `uses`.
    fn resolve(&self, uses: &str) -> Option<String> {
        let path = uses.trim_start_matches("./").trim_end_matches('/');
        let directory = if path.is_empty() { String::new() } else { format!("{path}/") };
        [path.to_owned(), format!("{directory}action.yml"), format!("{directory}action.yaml")]
            .into_iter()
            .find(|path| self.tree.contains_key(path))
    }
}

/// Why the run of the workflow `path`, called `name`, on `commit` must not be
/// repeated. `default` is the last commit of the default branch: what follows
/// other workflows is decided there.
pub(super) async fn of_workflow(
    client: &Installation,
    repo: &Repo,
    (path, name): (&str, &str),
    commit: &str,
    default: &str,
) -> ApiResult<Option<String>> {
    let unlisted = || Ok(Some("the repository has more files than GitHub lists".to_owned()));
    let Some(files) = Files::of(client, repo, default).await? else { return unlisted() };
    for other in files.tree.keys().filter(|other| other.starts_with(DIR)) {
        if files.read(other).await?.is_none_or(|file| follows(&file, name, path)) {
            return Ok(Some(format!("{other} may start whenever {name} has run")));
        }
    }
    let Some(files) = Files::of(client, repo, commit).await? else { return unlisted() };
    let (mut left, mut seen) = (vec![path.to_owned()], BTreeSet::new());
    while let Some(path) = left.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let Some(file) = files.read(&path).await? else { return Ok(Some(format!("{path} cannot be read"))) };
        match judge(&file) {
            Err(why) => return Ok(Some(format!("{path} {why}"))),
            Ok(used) => {
                for uses in used {
                    let Some(file) = files.resolve(&uses) else { return Ok(Some(format!("{uses} cannot be read"))) };
                    left.push(file);
                }
            }
        }
    }
    Ok(None)
}

/// Whether the workflow `file` starts when the one called `name` completed.
fn follows(file: &str, name: &str, path: &str) -> bool {
    let Ok(workflow) = serde_norway::from_str::<Value>(file) else { return file.contains("workflow_run") };
    const TRIGGER: &str = "workflow_run";
    let names = match &workflow["on"] {
        Value::Object(on) => match on.get(TRIGGER) {
            Some(trigger) => &trigger["workflows"],
            None => return false,
        },
        Value::Array(on) => return on.iter().any(|event| event == TRIGGER),
        on => return on == TRIGGER,
    };
    let is_it = |other: &str| {
        let other = other.trim();
        other.eq_ignore_ascii_case(name.trim()) || path.ends_with(other) || other.contains(['*', '?', '[', '!', '$'])
    };
    match names {
        Value::String(one) => is_it(one),
        Value::Array(names) => names.iter().any(|other| other.as_str().is_none_or(is_it)),
        _ => true,
    }
}

fn may_write(permissions: &Value) -> bool {
    match permissions {
        Value::Object(each) => each.iter().any(|(name, level)| level == "write" && !HARMLESS.contains(&name.as_str())),
        all => all == "write-all",
    }
}

/// Whether what is done depends on what started the workflow.
fn reads_origin(part: &Value) -> bool {
    let text = part.to_string().to_lowercase().replace(char::is_whitespace, "");
    ORIGIN.iter().any(|origin| text.contains(origin))
}

/// Whether a step is for pull requests only.
fn is_for_pulls(step: &Value) -> bool {
    let when: String = text(&step["if"]).replace(char::is_whitespace, "").replace('"', "'");
    when.trim_start_matches("${{").trim_end_matches("}}") == "github.event_name=='pull_request'"
}

/// The local files a workflow or an action uses, or what it may do besides its
/// checks.
fn judge(file: &str) -> Result<Vec<String>, String> {
    let file: Value = serde_norway::from_str(file).map_err(|_| "cannot be read".to_owned())?;
    let origin = "does not do the same for every event, so it may deploy or release something";
    if may_write(&file["permissions"]) {
        return Err("may write to the repository".into());
    }
    if reads_origin(&file["env"]) {
        return Err(origin.into());
    }
    let mut used = Vec::new();
    let mut steps: Vec<&Value> = items(&file["runs"]["steps"]).iter().collect();
    for (id, job) in file["jobs"].as_object().into_iter().flatten() {
        if !job["environment"].is_null() {
            return Err(format!("deploys to an environment in its job {id}"));
        }
        if may_write(&job["permissions"]) {
            return Err(format!("may write to the repository in its job {id}"));
        }
        if ["env", "with", "strategy", "container", "services"].iter().any(|key| reads_origin(&job[*key])) {
            return Err(origin.into());
        }
        match text(&job["uses"]) {
            uses if uses.is_empty() => {}
            uses if uses.starts_with("./") => used.push(uses),
            uses => return Err(format!("uses {uses}, which carrier does not read")),
        }
        steps.extend(items(&job["steps"]));
    }
    for step in steps.into_iter().filter(|step| !is_for_pulls(step)) {
        if reads_origin(step) {
            return Err(origin.into());
        }
        let uses = text(&step["uses"]);
        if uses.starts_with("./") {
            used.push(uses);
        }
    }
    Ok(used)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CI: &str = "name: CI\non: [push, pull_request]\npermissions: {contents: read, checks: write}\n\
                      concurrency: {group: \"${{ github.ref }}\"}\njobs:\n  lint:\n    steps:\n";

    #[test]
    fn a_step_that_only_checks_has_no_effects() {
        for step in [
            "{run: make lint}",
            "{uses: actions/checkout@v4}",
            "{if: \"github.event_name == 'pull_request'\", run: \"comment ${{ github.event.number }}\"}",
        ] {
            assert_eq!(judge(&format!("{CI}      - {step}\n")), Ok(vec![]), "{step}");
        }
        assert_eq!(
            judge(&format!("{CI}      - {{uses: ./.github/actions/x}}\n")),
            Ok(vec!["./.github/actions/x".into()])
        );
    }

    #[test]
    fn whatever_may_do_more_is_refused() {
        for step in [
            "{if: \"github.event_name == 'push'\", run: make release}",
            "{if: \"github.ref == 'refs/heads/main'\", run: make release}",
            "{uses: docker/build-push-action@v6, with: {push: \"${{ github.event_name != 'pull_request' }}\"}}",
            "{run: 'test \"$GITHUB_REF_NAME\" = main && make release'}",
        ] {
            assert!(judge(&format!("{CI}      - {step}\n")).is_err(), "{step}");
        }
        for job in [
            "{environment: production, steps: [{run: a}]}",
            "{permissions: {id-token: write}, steps: [{run: a}]}",
            "{permissions: write-all, steps: [{run: a}]}",
            "{uses: acme/ci/.github/workflows/all.yml@v1}",
        ] {
            assert!(judge(&format!("on: push\njobs: {{a: {job}}}")).is_err(), "{job}");
        }
        assert!(judge("on: push\npermissions: {contents: write}\njobs: {}").is_err());
        assert!(judge("on: [").is_err());
    }

    #[test]
    fn a_workflow_that_follows_another_is_found() {
        let on = |trigger: &str| {
            follows(&format!("name: Deploy\non: {trigger}\njobs: {{}}\n"), "CI", ".github/workflows/ci.yml")
        };
        for trigger in [
            "workflow_run",
            "[push, workflow_run]",
            "{workflow_run: {workflows: [Other, CI], types: [completed]}}",
            "{workflow_run: {workflows: ci}}",
            "{workflow_run: {workflows: ['C*']}}",
            "{workflow_run: {types: [completed]}}",
        ] {
            assert!(on(trigger), "{trigger}");
        }
        for trigger in ["push", "[push]", "{push: {branches: [main]}}", "{workflow_run: {workflows: [Other]}}"] {
            assert!(!on(trigger), "{trigger}");
        }
    }
}

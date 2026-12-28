//! What an agent may not do with carrier's name, whatever its token could.
//!
//! An installation token knows repositories and permissions, no branches and no
//! labels. So the broker asks here before it passes a call on: agents never
//! write to branches that people or workflows release from, never merge, and
//! never touch the labels and records that say what carrier validated. A tool
//! nobody here knows is refused unless its server calls it read-only.

use carrier_core::{Error, Object, Result, Value};

use super::api::{Installation, Repo};
use super::approval::looks_like_record;
use super::events::label_names;
use super::settings::GitHub;
use super::setups::PROPOSAL_BRANCH;
use super::{approval, base, forks};
use crate::shared::json::text;

/// Whose meaning is carrier's: GitHub shows the App as the one who set them.
const LABELS: [&str; 4] = [approval::LABEL, "carrier-fixing", "carrier-needs-human", "carrier-waiting"];
/// Of branches only carrier creates.
const BRANCHES: [&str; 3] = [base::BRANCH, forks::BRANCH, PROPOSAL_BRANCH];

/// What a tool of GitHub's server does, as far as it matters here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Reads,
    /// Writes files to `branch`.
    Files,
    CreatesBranch,
    OpensPull,
    /// Merges the base branch into the pull request's.
    UpdatesBranch,
    /// Writes an issue or a pull request, maybe its labels.
    Issue,
    /// Creates, renames or deletes a label.
    Label,
    /// Comments, reviews and what else changes no code and no label.
    Other,
    Merges,
}

/// `None`: not known.
fn kind(tool: &str) -> Option<Kind> {
    const READS: [&str; 3] = ["get_", "list_", "search_"];
    Some(match tool {
        "actions_get" | "actions_list" => Kind::Reads,
        _ if READS.iter().any(|start| tool.starts_with(start)) || tool.ends_with("_read") => Kind::Reads,
        "push_files" | "create_or_update_file" | "delete_file" => Kind::Files,
        "create_branch" => Kind::CreatesBranch,
        "create_pull_request" | "create_pull_request_with_copilot" => Kind::OpensPull,
        "update_pull_request_branch" => Kind::UpdatesBranch,
        "issue_write" | "create_issue" | "update_issue" | "update_issue_labels" | "update_pull_request" => Kind::Issue,
        "label_write" | "create_label" | "update_label" | "delete_label" => Kind::Label,
        "merge_pull_request" | "enable_pull_request_auto_merge" => Kind::Merges,
        "add_comment_to_pending_review"
        | "add_discussion_comment"
        | "add_issue_comment"
        | "add_pull_request_review_comment"
        | "add_pull_request_review_comment_to_pending_review"
        | "add_reply_to_pull_request_comment"
        | "add_sub_issue"
        | "remove_sub_issue"
        | "reprioritize_sub_issue"
        | "sub_issue_write"
        | "assign_copilot_to_issue"
        | "create_and_submit_pull_request_review"
        | "create_pending_pull_request_review"
        | "create_pull_request_review"
        | "delete_pending_pull_request_review"
        | "discussion_comment_write"
        | "submit_pending_pull_request_review"
        | "pull_request_review_write"
        | "request_copilot_review"
        | "request_pull_request_reviewers"
        | "update_issue_assignees"
        | "update_issue_body"
        | "update_issue_milestone"
        | "update_issue_state"
        | "update_issue_title"
        | "update_issue_type"
        | "update_pull_request_body"
        | "update_pull_request_draft_state"
        | "update_pull_request_state"
        | "update_pull_request_title"
        | "actions_run_trigger"
        | "run_workflow"
        | "rerun_workflow_run"
        | "rerun_failed_jobs"
        | "cancel_workflow_run"
        | "create_repository"
        | "fork_repository"
        | "create_gist"
        | "update_gist"
        | "projects_write" => Kind::Other,
        _ => return None,
    })
}

/// Whether it is known here what `tool` does.
pub(crate) fn is_known(tool: &str) -> bool {
    kind(tool).is_some()
}

/// Whether the texts of a call hold what could pass for an approval of
/// carrier. In a file it means nothing.
pub(crate) fn forges_approval(tool: &str, arguments: &Object) -> bool {
    fn is_in(value: &Value) -> bool {
        match value {
            Value::String(text) => looks_like_record(text),
            Value::Array(all) => all.iter().any(is_in),
            Value::Object(fields) => fields.values().any(is_in),
            _ => false,
        }
    }
    !matches!(kind(tool), Some(Kind::Files | Kind::Reads)) && arguments.values().any(is_in)
}

fn own_labels(names: impl IntoIterator<Item = String>) -> Vec<&'static str> {
    let names: Vec<String> = names.into_iter().map(|name| name.trim().to_lowercase()).collect();
    LABELS.into_iter().filter(|label| names.iter().any(|name| name == label)).collect()
}

/// The labels a call sets; `None` when it leaves them alone.
fn set_labels(arguments: &Object) -> Option<Vec<String>> {
    let name = |label: &Value| if label.is_object() { text(&label["name"]) } else { text(label) };
    match arguments.get("labels")? {
        Value::Null => None,
        Value::Array(labels) => Some(labels.iter().map(name).collect()),
        other => Some(text(other).split(',').map(str::to_owned).collect()),
    }
}

/// `main` of `main`, `refs/heads/main` and `owner:main`.
fn branch_name(written: &str) -> &str {
    let name = written.trim();
    let name = name.strip_prefix("refs/heads/").or_else(|| name.strip_prefix("heads/")).unwrap_or(name);
    // No name of a branch has a colon.
    name.split_once(':').map_or(name, |(_, name)| name)
}

/// `7` of `7` and `"7"`. Not of `7.0`, which servers may read as 7 as well.
fn whole_number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.trim().parse().ok())
}

fn is_carriers(branch: &str) -> bool {
    BRANCHES.iter().any(|prefix| branch.to_lowercase().starts_with(prefix))
}

struct Call<'a> {
    client: Installation,
    repo: Repo,
    arguments: &'a Object,
}

impl Call<'_> {
    fn field(&self, names: &[&str]) -> String {
        let values = names.iter().filter_map(|name| self.arguments.get(*name)).map(text);
        values.into_iter().find(|value| !value.trim().is_empty()).unwrap_or_default()
    }

    /// The issue or pull request of the call; `None`: it names none. `Err`: what
    /// the server would take is not certain, so nothing can be checked.
    fn number(&self) -> std::result::Result<Option<u64>, String> {
        let names = ["issue_number", "issueNumber", "pullNumber", "pull_number", "number"];
        let mut found = None;
        for value in names.iter().filter_map(|name| self.arguments.get(*name)).filter(|value| !value.is_null()) {
            let number = whole_number(value).ok_or("write the number as a whole number")?;
            if found.is_some_and(|other| other != number) {
                return Err("name one issue or pull request, not several".into());
            }
            found = Some(number);
        }
        Ok(found)
    }

    /// Whether the branch is protected; `None`: there is none.
    async fn is_protected(&self, branch: &str) -> Result<Option<bool>> {
        match self.client.is_branch_protected(&self.repo, branch).await {
            Ok(protected) => Ok(Some(protected)),
            Err(error) if error.is(404) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn files(&self) -> Result<Option<String>> {
        let written = self.field(&["branch"]);
        let branch = branch_name(&written);
        if branch.is_empty() {
            return Ok(Some("name the branch: without one this would go to the default branch".into()));
        }
        let is_there = match self.is_protected(branch).await? {
            Some(true) => return Ok(Some(protected(branch))),
            Some(false) => true,
            None => false,
        };
        // Coders work on pull requests carrier opened, but not on what it proposes to people.
        let is_free = !is_carriers(branch) || (is_there && !branch.to_lowercase().starts_with(PROPOSAL_BRANCH));
        Ok((!is_free).then(|| reserved(branch)))
    }

    async fn new_branch(&self) -> Result<Option<String>> {
        let written = self.field(&["branch", "ref", "name"]);
        let branch = branch_name(&written);
        if is_carriers(branch) {
            return Ok(Some(reserved(branch)));
        }
        Ok((self.is_protected(branch).await? == Some(true)).then(|| protected(branch)))
    }

    /// The head of the pull request gets commits.
    async fn updated_branch(&self) -> Result<Option<String>> {
        let number = match self.number() {
            Ok(Some(number)) => number,
            Ok(None) => return Ok(Some("name the pull request".into())),
            Err(why) => return Ok(Some(why)),
        };
        let pr = self.client.pull(&self.repo, number).await?;
        let branch = text(&pr["head"]["ref"]);
        let is_here = text(&pr["head"]["repo"]["full_name"]).eq_ignore_ascii_case(self.repo.as_str());
        Ok((is_here && self.is_protected(&branch).await? != Some(false)).then(|| protected(&branch)))
    }

    async fn issue(&self) -> Result<Option<String>> {
        let Some(wanted) = set_labels(self.arguments) else { return Ok(None) };
        let wanted = own_labels(wanted);
        // The new list replaces the old one.
        let now = match self.number() {
            Ok(Some(number)) => own_labels(label_names(&self.client.issue(&self.repo, number).await?)),
            Ok(None) if self.field(&["method"]).trim().eq_ignore_ascii_case("update") => {
                return Ok(Some("name the issue".into()));
            }
            Ok(None) => Vec::new(),
            Err(why) => return Ok(Some(why)),
        };
        let changed: Vec<&str> =
            LABELS.into_iter().filter(|label| wanted.contains(label) != now.contains(label)).collect();
        Ok((!changed.is_empty()).then(|| {
            format!(
                "only carrier adds and removes its own labels ({}). `labels` replaces all labels: list these as they \
                 are now",
                changed.join(", ")
            )
        }))
    }
}

fn protected(branch: &str) -> String {
    format!(
        "agents never write to '{branch}': it is the default branch or protected. Push to a branch of your own and \
         open a pull request"
    )
}

fn reserved(branch: &str) -> String {
    format!("only carrier creates branches such as '{branch}': use another name")
}

/// Why the call is not passed on; what it writes to is read as the App, not with
/// the limits of the agent. `is_read_only`: the server says so itself.
pub(crate) async fn refusal(
    github: &GitHub,
    tool: &str,
    arguments: &Object,
    is_read_only: bool,
) -> Result<Option<String>> {
    let kind = match kind(tool) {
        Some(Kind::Reads) => return Ok(None),
        None if is_read_only => return Ok(None),
        None => return Ok(Some(format!("carrier does not know what '{tool}' writes, so agents may not call it"))),
        Some(kind) => kind,
    };
    if kind == Kind::Merges {
        return Ok(Some("agents never merge pull requests: carrier or a person does".into()));
    }
    if forges_approval(tool, arguments) {
        return Ok(Some("only carrier writes what looks like its approval".into()));
    }
    let name = |key: &str| arguments.get(key).map(text).unwrap_or_default();
    match kind {
        Kind::OpensPull if is_carriers(branch_name(&name("head"))) => {
            return Ok(Some(reserved(branch_name(&name("head")))));
        }
        Kind::Label if !own_labels([name("name"), name("new_name")]).is_empty() => {
            return Ok(Some("only carrier changes its own labels".into()));
        }
        // Whatever the tool is: labels are set in `issue` only, which compares them.
        Kind::OpensPull | Kind::Label | Kind::Other => {
            let own = own_labels(set_labels(arguments).unwrap_or_default());
            return Ok((!own.is_empty()).then(|| format!("only carrier adds its own labels ({})", own.join(", "))));
        }
        _ => {}
    }
    let repo = Repo::parse(&format!("{}/{}", name("owner").trim(), name("repo").trim()))?;
    let client = github.client_for("", repo.as_str()).await?;
    let call = Call { client, repo, arguments };
    match kind {
        Kind::Files => call.files().await,
        Kind::CreatesBranch => call.new_branch().await,
        Kind::UpdatesBranch => call.updated_branch().await,
        Kind::Issue => call.issue().await,
        _ => Err(Error::internal("a tool without a check")),
    }
}

#[cfg(test)]
#[path = "agent_writes_tests.rs"]
mod tests;

//! GitHub webhook deliveries as flat events a routing rule can act on.
//!
//! One delivery becomes zero or more [`GitHubEvent`]s: a finished check yields
//! one per pull request it ran for, or one for its branch. Issue titles, bodies
//! and comments are written by whoever may open an issue: untrusted input, cut
//! to [`MAX_TEXT`].

use carrier_core::{Object, Value};
use serde::{Deserialize, Serialize};

use super::update_type::{UpdateSource, UpdateType};
use crate::shared::json::{cut, first_text, items, text};

/// Issue and comment bodies are cut to this many characters.
pub const MAX_TEXT: usize = 8000;
const MAX_TITLE: usize = 512;

/// Conclusions that count as green.
pub(super) const SUCCESS: &str = "success";
pub const GREEN_CONCLUSIONS: [&str; 3] = [SUCCESS, "neutral", "skipped"];

/// Events a rule can match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    CheckRun,
    CheckSuite,
    PullRequest,
    Push,
    DependabotAlert,
    Issues,
    IssueComment,
}

impl EventKind {
    pub const ALL: [Self; 7] = [
        Self::CheckRun,
        Self::CheckSuite,
        Self::PullRequest,
        Self::Push,
        Self::DependabotAlert,
        Self::Issues,
        Self::IssueComment,
    ];

    /// The `X-GitHub-Event` name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CheckRun => "check_run",
            Self::CheckSuite => "check_suite",
            Self::PullRequest => "pull_request",
            Self::Push => "push",
            Self::DependabotAlert => "dependabot_alert",
            Self::Issues => "issues",
            Self::IssueComment => "issue_comment",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }

    pub fn is_issue(self) -> bool {
        matches!(self, Self::Issues | Self::IssueComment)
    }
}

/// A label a person removed from a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unlabeled {
    pub label: String,
    /// When, in digits that sort like the time: tells one removal from the next.
    pub at: String,
}

/// One thing that happened, as rules match it and as the started workflow gets
/// it (`trigger_payload`). Every key is always present, empty when it does not
/// apply, so templates can name it without checking the event first.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GitHubEvent {
    pub event: EventKind,
    pub action: String,
    pub delivery_id: String,
    pub installation_id: String,
    pub repo: String,
    pub sender: String,
    pub branch: String,
    pub sha: String,
    pub conclusion: String,
    pub check_name: String,
    pub check_url: String,
    pub check_app: String,
    pub pr_number: Option<u64>,
    pub pr_title: String,
    pub pr_url: String,
    pub pr_author: String,
    pub base_branch: String,
    pub head_branch: String,
    pub pr_state: String,
    pub pr_draft: bool,
    pub pr_merged: bool,
    /// Whether its branch is in another repository, whose owner decides what
    /// is in it. `null`: not known, which must be treated like `true`.
    pub pr_from_fork: Option<bool>,
    /// GitHub says it cannot be merged. Not for workflows, which ask again.
    #[serde(skip)]
    pub pr_conflicts: bool,
    /// Whether an update of Dependabot has commits that are not Dependabot's own, merges
    /// of the base branch included; `None`: it is no such update, or not known.
    #[serde(skip)]
    pub pr_edited: Option<bool>,
    /// The update type as the head commit alone tells it, whoever made that.
    #[serde(skip)]
    pub head_update_type: Option<UpdateType>,
    /// Set when the event says that the base branch is another one now: names
    /// this change for the deduplication, as the head commit stays the same.
    #[serde(skip)]
    pub retargeted: Option<String>,
    /// Set when a person removed a label of a pull request.
    #[serde(skip)]
    pub unlabeled: Option<Unlabeled>,
    pub labels: Vec<String>,
    pub update_type: Option<UpdateType>,
    pub update_type_source: Option<UpdateSource>,
    pub alert_number: Option<u64>,
    pub alert_severity: String,
    pub alert_package: String,
    pub alert_url: String,
    pub alert_state: String,
    pub issue_number: Option<u64>,
    pub issue_title: String,
    pub issue_body: String,
    pub issue_url: String,
    pub issue_author: String,
    pub issue_labels: Vec<String>,
    pub issue_state: String,
    pub issue_is_pr: bool,
    /// The label an `issues: labeled` delivery is about.
    pub label: String,
    pub comment_id: Option<u64>,
    pub comment_body: String,
    pub comment_author: String,
    pub comment_url: String,
    pub via_app: String,
    pub via_app_id: String,
    /// Every check of the commit; only when a rule waited for all of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all_check_runs: Option<Vec<Value>>,
}

impl GitHubEvent {
    /// An event with nothing but its kind and repository.
    pub fn new(event: EventKind, repo: impl Into<String>) -> Self {
        let empty = String::new;
        Self {
            event,
            action: empty(),
            delivery_id: empty(),
            installation_id: empty(),
            repo: repo.into(),
            sender: empty(),
            branch: empty(),
            sha: empty(),
            conclusion: empty(),
            check_name: empty(),
            check_url: empty(),
            check_app: empty(),
            pr_number: None,
            pr_title: empty(),
            pr_url: empty(),
            pr_author: empty(),
            base_branch: empty(),
            head_branch: empty(),
            pr_state: empty(),
            pr_draft: false,
            pr_merged: false,
            pr_from_fork: None,
            pr_conflicts: false,
            pr_edited: None,
            head_update_type: None,
            retargeted: None,
            unlabeled: None,
            labels: Vec::new(),
            update_type: None,
            update_type_source: None,
            alert_number: None,
            alert_severity: empty(),
            alert_package: empty(),
            alert_url: empty(),
            alert_state: empty(),
            issue_number: None,
            issue_title: empty(),
            issue_body: empty(),
            issue_url: empty(),
            issue_author: empty(),
            issue_labels: Vec::new(),
            issue_state: empty(),
            issue_is_pr: false,
            label: empty(),
            comment_id: None,
            comment_body: empty(),
            comment_author: empty(),
            comment_url: empty(),
            via_app: empty(),
            via_app_id: empty(),
            all_check_runs: None,
        }
    }

    /// Fill the `pr_*` keys, branches, head commit and labels from a pull
    /// request object (webhook or REST).
    pub fn set_pull_request(&mut self, pr: &Value) {
        self.pr_number = pr["number"].as_u64();
        self.pr_title = text(&pr["title"]);
        self.pr_url = text(&pr["html_url"]);
        self.pr_author = text(&pr["user"]["login"]);
        self.base_branch = text(&pr["base"]["ref"]);
        self.head_branch = text(&pr["head"]["ref"]);
        self.sha = text(&pr["head"]["sha"]);
        self.pr_state = text(&pr["state"]);
        self.pr_draft = pr["draft"].as_bool().unwrap_or_default();
        self.pr_merged = pr["merged"].as_bool().unwrap_or_default() || !pr["merged_at"].is_null();
        // The repository of a fork that was deleted is `null`.
        let base = text(&pr["base"]["repo"]["full_name"]);
        self.pr_from_fork = (!base.is_empty()).then(|| text(&pr["head"]["repo"]["full_name"]) != base);
        self.pr_conflicts = pr["mergeable"] == false;
        self.labels = label_names(pr);
    }

    /// The branch rules match: a pull request's base, else the event's branch.
    pub fn rule_branch(&self) -> &str {
        if self.pr_number.is_some() {
            &self.base_branch
        } else {
            &self.branch
        }
    }

    /// The size `update_types` of rules match: the larger of the update's own
    /// and what the head commit says. What `auto_merge` refuses because of the
    /// head commit is no small update for a rule either, or the rule would claim
    /// it and leave it to nobody.
    pub fn size_for_rules(&self) -> Option<UpdateType> {
        self.update_type.max(self.head_update_type)
    }

    /// Whom a rule's `authors` is about: of the comment, the issue or the pull
    /// request.
    pub fn author(&self) -> &str {
        match self.event {
            EventKind::IssueComment => &self.comment_author,
            EventKind::Issues => &self.issue_author,
            _ => &self.pr_author,
        }
    }

    /// Whether carrier's own App caused the event (a comment a step or an agent
    /// wrote): such events must never start anything again.
    pub fn is_own(&self, app_id: &str, app_slug: &str) -> bool {
        let slug = app_slug.trim().to_lowercase();
        let app_id = app_id.trim();
        if !app_id.is_empty() && self.via_app_id == app_id {
            return true;
        }
        if slug.is_empty() {
            return false;
        }
        let bot = format!("{slug}[bot]");
        self.via_app.to_lowercase() == slug
            || [&self.sender, &self.comment_author].iter().any(|login| login.to_lowercase() == bot)
    }

    /// One line describing the event: the request of the run it starts.
    pub fn request_text(&self) -> String {
        let mut place = self.repo.clone();
        if let Some(number) = self.pr_number.or(self.issue_number) {
            place += &format!("#{number}");
            let title = if self.pr_title.is_empty() { &self.issue_title } else { &self.pr_title };
            if !title.is_empty() {
                place += &format!(" ({title})");
            }
        } else if !self.branch.is_empty() {
            place += &format!("@{}", self.branch);
        }
        let mut detail = if self.conclusion.is_empty() { self.action.clone() } else { self.conclusion.clone() };
        if !self.check_name.is_empty() {
            detail = format!("{}: {detail}", self.check_name);
        }
        format!("GitHub {} {place} {detail}", self.event.as_str().replace('_', " ")).trim().to_owned()
    }

    /// The event as a run's `trigger_payload`.
    pub fn to_object(&self) -> Object {
        let Ok(Value::Object(mut fields)) = serde_json::to_value(self) else { return Object::new() };
        for key in ["update_type", "update_type_source"] {
            if fields.get(key).is_some_and(Value::is_null) {
                fields.insert(key.to_owned(), Value::String(String::new()));
            }
        }
        fields
    }
}

pub(super) fn label_names(object: &Value) -> Vec<String> {
    items(&object["labels"]).iter().filter(|l| l.is_object()).map(|l| text(&l["name"])).collect()
}

fn untrusted(value: &Value, limit: usize) -> String {
    let full = text(value);
    if full.chars().count() <= limit {
        full
    } else {
        cut(&full, limit) + "\n[... cut by carrier]"
    }
}

/// The routable events of one verified delivery.
pub fn events(kind: EventKind, payload: &Value, delivery_id: &str) -> Vec<GitHubEvent> {
    let mut base = GitHubEvent::new(kind, text(&payload["repository"]["full_name"]));
    if base.repo.is_empty() {
        return Vec::new();
    }
    base.action = text(&payload["action"]);
    base.delivery_id = delivery_id.to_owned();
    base.installation_id = text(&payload["installation"]["id"]);
    base.sender = text(&payload["sender"]["login"]);
    match kind {
        EventKind::CheckRun | EventKind::CheckSuite => checks(base, &payload[kind.as_str()], kind),
        EventKind::Issues | EventKind::IssueComment => issue(base, payload).into_iter().collect(),
        EventKind::PullRequest => pull_request(base, payload).into_iter().collect(),
        EventKind::Push => push(base, payload).into_iter().collect(),
        EventKind::DependabotAlert => alert(base, &payload["alert"]).into_iter().collect(),
    }
}

fn checks(mut base: GitHubEvent, check: &Value, kind: EventKind) -> Vec<GitHubEvent> {
    if base.action != "completed" || !check.is_object() {
        return Vec::new();
    }
    let suite = if kind == EventKind::CheckSuite { check } else { &check["check_suite"] };
    base.branch = first_text([&suite["head_branch"], &check["head_branch"]]);
    base.sha = text(&check["head_sha"]);
    base.conclusion = text(&check["conclusion"]);
    base.check_name = first_text([&check["name"], &check["app"]["name"]]);
    base.check_url = first_text([&check["details_url"], &check["html_url"], &check["url"]]);
    base.check_app = text(&check["app"]["slug"]);
    let for_pull_requests: Vec<_> = items(&check["pull_requests"])
        .iter()
        .filter(|pr| pr["number"].as_u64().is_some_and(|n| n > 0))
        .map(|pr| GitHubEvent {
            pr_number: pr["number"].as_u64(),
            base_branch: text(&pr["base"]["ref"]),
            head_branch: text(&pr["head"]["ref"]),
            ..base.clone()
        })
        .collect();
    if for_pull_requests.is_empty() {
        // GitHub reports Dependabot's own update job as a check of the default branch. When it
        // fails, the branch is not broken: no commit to the repository repairs it.
        if base.check_app == "github-actions" && base.check_name == "Dependabot" {
            return Vec::new();
        }
        vec![base]
    } else {
        for_pull_requests
    }
}

fn issue(mut event: GitHubEvent, payload: &Value) -> Option<GitHubEvent> {
    let (issue, comment) = (&payload["issue"], &payload["comment"]);
    event.issue_number = Some(issue["number"].as_u64()?);
    let is_comment = event.event == EventKind::IssueComment;
    if is_comment && (event.action != "created" || !comment.is_object()) {
        return None;
    }
    // The App that wrote the comment, or the issue when it was just opened.
    // Later `issues` actions are someone else acting on it: `sender`.
    let via = if is_comment {
        &comment["performed_via_github_app"]
    } else if event.action == "opened" {
        &issue["performed_via_github_app"]
    } else {
        &Value::Null
    };
    event.via_app = text(&via["slug"]);
    event.via_app_id = text(&via["id"]);
    event.issue_title = untrusted(&issue["title"], MAX_TITLE);
    event.issue_body = untrusted(&issue["body"], MAX_TEXT);
    event.issue_url = text(&issue["html_url"]);
    event.issue_author = text(&issue["user"]["login"]);
    event.issue_labels = label_names(issue);
    event.issue_state = text(&issue["state"]);
    event.issue_is_pr = issue["pull_request"].is_object();
    event.labels = event.issue_labels.clone();
    event.label = text(&payload["label"]["name"]);
    if event.issue_is_pr {
        event.pr_number = event.issue_number;
        event.pr_title = event.issue_title.clone();
        event.pr_url = event.issue_url.clone();
        event.pr_author = event.issue_author.clone();
        event.pr_state = event.issue_state.clone();
    }
    if is_comment {
        event.comment_id = comment["id"].as_u64();
        event.comment_body = untrusted(&comment["body"], MAX_TEXT);
        event.comment_author = text(&comment["user"]["login"]);
        event.comment_url = text(&comment["html_url"]);
    }
    Some(event)
}

/// When a pull request last changed, without punctuation.
fn changed_at(pr: &Value) -> String {
    text(&pr["updated_at"]).chars().filter(char::is_ascii_alphanumeric).collect()
}

/// Whether an account belongs to a person. GitHub calls every App, carrier's own
/// included, a `Bot` and ends its login with `[bot]`; whom it says nothing about
/// is none.
fn is_person(account: &Value) -> bool {
    account["type"] == "User" && !text(&account["login"]).to_lowercase().ends_with("[bot]")
}

fn pull_request(mut event: GitHubEvent, payload: &Value) -> Option<GitHubEvent> {
    let pr = &payload["pull_request"];
    pr["number"].as_u64()?;
    event.set_pull_request(pr);
    event.branch = event.head_branch.clone();
    if event.action == "edited" && payload["changes"]["base"]["ref"]["from"].is_string() {
        // With the time: it may come back to a branch it had before.
        event.retargeted = Some(format!("{}@{}", event.base_branch, changed_at(pr)));
    }
    if event.action == "unlabeled" && is_person(&payload["sender"]) {
        event.unlabeled = Some(Unlabeled { label: text(&payload["label"]["name"]), at: changed_at(pr) });
    }
    Some(event)
}

/// Pushes to branches; tags and deletions are not events.
fn push(mut event: GitHubEvent, payload: &Value) -> Option<GitHubEvent> {
    if payload["deleted"].as_bool().unwrap_or_default() {
        return None;
    }
    event.branch = payload["ref"].as_str()?.strip_prefix("refs/heads/")?.to_owned();
    event.sha = text(&payload["after"]);
    Some(event)
}

fn alert(mut event: GitHubEvent, alert: &Value) -> Option<GitHubEvent> {
    event.alert_number = Some(alert["number"].as_u64()?);
    event.alert_severity =
        first_text([&alert["security_advisory"]["severity"], &alert["security_vulnerability"]["severity"]]);
    event.alert_package = text(&alert["dependency"]["package"]["name"]);
    event.alert_url = text(&alert["html_url"]);
    event.alert_state = text(&alert["state"]);
    Some(event)
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;

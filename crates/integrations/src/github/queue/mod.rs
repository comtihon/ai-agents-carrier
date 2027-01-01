//! Whether carrier may merge a pull request into a branch by itself.
//!
//! [`look`] answers for one pull request and changes nothing. It takes updates
//! by Dependabot, and the pull request in which carrier repairs the branch:
//! - a patch or minor update that is only Dependabot's own commit, or
//! - what carrier approved at exactly this commit and for this branch.
//!
//! Merges of the base branch may follow either, if [`commits`] can prove that
//! they brought nothing else. Whatever GitHub does not say, or says only in
//! part, is a no.

mod commits;
mod job;
#[cfg(test)]
mod tests;

use carrier_core::Value;
use chrono::{DateTime, TimeDelta, Utc};

use super::api::{Installation, Repo};
use super::approval::{self, recorded, Record};
use super::events::label_names;
use super::policy::{any_glob, is_protected, Unapproved};
use super::pull_guard::{is_by, state_of, PullState};
use super::readiness::{checks, Check, Verdict};
use super::update_type::{all_names, of_dependabot, UpdateType};
use super::{base, events};
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};
pub(super) use commits::made_by;
use commits::{own_commits, same_change};

pub use job::MergeQueueJob;

pub(super) const DEPENDABOT: &str = "dependabot[bot]";
/// Somebody else has the pull request: a person or a running workflow.
const HELD: [&str; 4] = ["needs_human", "carrier-needs-human", "carrier-fixing", "carrier-waiting"];
/// How long the others wait for the checks of one that was brought up to date.
const PATIENCE: TimeDelta = TimeDelta::hours(1);
const PAGE: usize = 100;
const MAX_PAGES: usize = 10;

/// What holds for the pull requests of a repository.
#[derive(Debug, Clone, Copy)]
pub struct Rules<'a> {
    /// The branch they go into; never `main` or `master`.
    pub base: &'a str,
    /// Names of the checks that must have succeeded, and not been skipped.
    pub required_checks: &'a [&'a str],
    /// Slug of the App that reports them, such as `google-cloud-build`.
    pub required_app: &'a str,
    /// Slug of carrier's App.
    pub own_slug: &'a str,
    pub without_approval: Unapproved,
    /// Dependencies whose updates always need carrier's approval.
    pub approval_for: &'a [String],
    /// Files only a person merges a change of.
    pub person_for: &'a [String],
}

/// What to do with a pull request, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Merge exactly `head`, provided that it contains the tip of the base branch.
    Merge { head: String, why: String },
    /// It was just brought up to date: the others wait until its checks end.
    Wait(String),
    /// Take `carrier-approved` back, so that carrier looks at it again.
    AskAgain(String),
    /// Not now, and the next one gets its turn.
    Leave(String),
}

fn leave(why: impl Into<String>) -> ApiResult<Decision> {
    Ok(Decision::Leave(why.into()))
}

/// Look at pull request `number` once.
pub async fn look(client: &Installation, repo: &Repo, number: u64, rules: &Rules<'_>) -> ApiResult<Decision> {
    let bot = format!("{}[bot]", rules.own_slug);
    let pr = client.pull(repo, number).await?;
    // No agent can open such a pull request: carrier refuses them the branch.
    let repairs = is_by(&pr, &bot) && text(&pr["head"]["ref"]).starts_with(base::BRANCH);
    let labels = label_names(&pr);
    if let Some(why) = refusal(&pr, repo, number, rules, repairs, &labels) {
        return leave(why);
    }
    let head = text(&pr["head"]["sha"]);
    let path = format!("/repos/{}/pulls/{number}", repo.as_str());
    let all = listed(client, &format!("{path}/commits"), "listing the commits").await?;
    let Some(all) = all.filter(|all| {
        pr["commits"].as_u64() == Some(all.len() as u64) && all.last().is_some_and(|last| last["sha"] == *head)
    }) else {
        return leave("GitHub does not list all of its commits");
    };
    let own = own_commits(client, repo, rules.base, &all, &bot).await?;
    let is_updated = own < all.len();
    let approved = labels.iter().any(|label| label == approval::LABEL);

    let Some(found) = checks(client, repo, &head, rules.own_slug).await? else {
        return leave("GitHub does not list all of its checks");
    };
    match judge(&found, rules) {
        Checks::Green => {}
        Checks::Running(why) if is_updated && is_recent(all.last()) => return Ok(Decision::Wait(why)),
        Checks::Running(why) => return leave(why),
        Checks::Red(why) if approved => {
            let record = recorded(client, repo, number, &bot).await?;
            let is_edited = record.as_ref().is_some_and(Record::is_edited);
            let is_this = record.as_ref().and_then(|record| record.head_for(rules.base)) == Some(head.as_str());
            // The label keeps carrier away. It stays only where carrier approved this very commit.
            if is_edited || (is_this && !is_updated) {
                return leave(why);
            }
            return Ok(Decision::AskAgain(format!("{why}, and carrier approved it before this commit")));
        }
        Checks::Red(why) => return leave(why),
    }

    let files = listed(client, &format!("{path}/files"), "listing the files").await?;
    let Some(files) = files.filter(|files| pr["changed_files"].as_u64() == Some(files.len() as u64)) else {
        return leave("GitHub does not list all of its files");
    };
    if let Some(file) = files.iter().find_map(|file| for_a_person(file, rules.person_for)) {
        return leave(format!("it changes '{file}', which is in person_for: a person merges it"));
    }

    let needs_approval =
        if repairs { Some(format!("it repairs {}", rules.base)) } else { not_plain(&all[..own], rules) };
    let Some(big) = needs_approval else {
        return Ok(Decision::Merge { head, why: "patch or minor update, all checks are green".into() });
    };
    if !approved {
        return leave(format!("{big}, and carrier has not approved it"));
    }
    let Some(events) =
        listed(client, &format!("/repos/{}/issues/{number}/events", repo.as_str()), "listing the events").await?
    else {
        return leave("GitHub does not list all of its events");
    };
    if !is_labelled_by(&events, &bot) {
        return leave(format!("{big}, and {bot} did not add the label {}", approval::LABEL));
    }
    let Some(record) = recorded(client, repo, number, &bot).await? else {
        return leave(format!("{big}, and carrier's record of what it approved is missing"));
    };
    if record.is_edited() {
        return leave(format!("{big}, and somebody edited carrier's record of what it approved"));
    }
    if let Some(sha) = record.head_for(rules.base) {
        // Carrier looked at the update alone, or at what it became with the base branch in it.
        if all[own - 1..].iter().any(|commit| commit["sha"] == *sha) {
            return Ok(Decision::Merge { head, why: "carrier approved it, all checks are green".into() });
        }
        // Dependabot gives its commit a new place whenever the base branch moves.
        if own == 1 && same_change(client, repo, sha, &text(&all[0]["sha"])).await? {
            let why = format!("carrier approved the same change at {sha}, all checks are green");
            return Ok(Decision::Merge { head, why });
        }
    }
    Ok(Decision::AskAgain(format!("{big}, and carrier approved another commit or base branch")))
}

/// Why the pull request is none of the queue's business now.
fn refusal(
    pr: &Value,
    repo: &Repo,
    number: u64,
    rules: &Rules<'_>,
    repairs: bool,
    labels: &[String],
) -> Option<String> {
    let base = text(&pr["base"]["ref"]);
    match state_of(pr, repo, number) {
        PullState::Over(why) => return Some(why),
        PullState::Open(state) if state != "open" => return Some(format!("it is {state}")),
        PullState::Open(_) => {}
    }
    if is_protected(rules.base) {
        return Some(format!("carrier merges nothing into '{}' by itself", rules.base));
    }
    if base != rules.base {
        return Some(format!("it goes into '{base}', not '{}'", rules.base));
    }
    if pr["draft"] != false {
        return Some("it is a draft".into());
    }
    if !repairs && !is_by(pr, DEPENDABOT) {
        return Some("it is neither Dependabot's nor a repair by carrier".into());
    }
    if !text(&pr["head"]["repo"]["full_name"]).eq_ignore_ascii_case(repo.as_str()) {
        return Some("its branch is in another repository".into());
    }
    if let Some(label) = labels.iter().find(|label| HELD.contains(&label.as_str())) {
        return Some(format!("it has the label {label}"));
    }
    (pr["mergeable"] != true).then(|| "it conflicts, or GitHub does not know yet".into())
}

enum Checks {
    Green,
    /// Some have not ended, or the required one has not begun.
    Running(String),
    Red(String),
}

fn judge(all: &[Check], rules: &Rules<'_>) -> Checks {
    let required = rules.required_checks;
    if required.is_empty() {
        return Checks::Running("no check is required".into());
    }
    let has_reported = |name: &&&str| all.iter().any(|check| check.name == **name && check.app == rules.required_app);
    if let Some(name) = required.iter().find(|name| !has_reported(name)) {
        return Checks::Running(format!("check '{name}' has not reported yet"));
    }
    if let Some(check) = all.iter().find(|check| check.verdict == Verdict::Pending) {
        return Checks::Running(format!("check '{}' is still running", check.name));
    }
    let is_red = |check: &&Check| {
        check.verdict == Verdict::Red
            || (required.contains(&check.name.as_str()) && check.conclusion != events::SUCCESS)
    };
    match all.iter().find(is_red) {
        Some(check) => Checks::Red(format!("check '{}' is red ({})", check.name, check.conclusion)),
        None => Checks::Green,
    }
}

/// Whether GitHub made the commit a moment ago.
fn is_recent(commit: Option<&Value>) -> bool {
    let made = commit.and_then(|commit| commit["commit"]["committer"]["date"].as_str()?.parse::<DateTime<Utc>>().ok());
    made.is_some_and(|made| Utc::now() - made <= PATIENCE)
}

/// The name of the file, old or new, that is on the list.
fn for_a_person(file: &Value, listed: &[String]) -> Option<String> {
    let names = [text(&file["filename"]), text(&file["previous_filename"])];
    names.into_iter().find(|name| any_glob(listed, name))
}

/// Why an update does not go in on green checks alone.
fn not_plain(own: &[Value], rules: &Rules<'_>) -> Option<String> {
    let [commit] = own else { return Some("it has commits that are not Dependabot's".into()) };
    if !made_by(commit, DEPENDABOT) {
        return Some("it has commits that are not Dependabot's".into());
    }
    let message = text(&commit["commit"]["message"]);
    let size = of_dependabot(&message);
    if size == UpdateType::Major {
        return Some("it is a major, breaking 0.x or language version update".into());
    }
    // `docker.io/library/postgres` is `postgres`, too.
    let is_listed = |name: &&str| {
        any_glob(rules.approval_for, name) || any_glob(rules.approval_for, name.rsplit('/').next().unwrap_or(name))
    };
    if let Some(name) = all_names(&message).into_iter().find(is_listed) {
        return Some(format!("it updates '{name}', which is in approval_for"));
    }
    (!rules.without_approval.allows(size))
        .then(|| format!("a {} update is more than without_approval lets in here", size.as_str()))
}

/// Whether `bot` was the last to add the label of an approval.
fn is_labelled_by(events: &[Value], bot: &str) -> bool {
    let added = |event: &&Value| event["event"] == "labeled" && event["label"]["name"] == approval::LABEL;
    events.iter().rfind(added).is_some_and(|event| text(&event["actor"]["login"]).eq_ignore_ascii_case(bot))
}

/// Everything GitHub lists at `path`; `None` when that is more than carrier reads.
async fn listed(client: &Installation, path: &str, what: &str) -> ApiResult<Option<Vec<Value>>> {
    let mut all = Vec::new();
    for page in 1..=MAX_PAGES {
        let batch = client.get(&format!("{path}?per_page={PAGE}&page={page}"), what).await?;
        all.extend_from_slice(items(&batch));
        if items(&batch).len() < PAGE {
            return Ok(Some(all));
        }
    }
    Ok(None)
}

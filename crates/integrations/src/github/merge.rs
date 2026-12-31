//! Merging pull requests under the guards of the policy.

use carrier_core::Value;

use super::api::{Installation, Repo};
use super::events::GitHubEvent;
use super::policy::{AutoMergePolicy, Checks, GitHubPolicy, MergeMethod};
use super::pull_guard::is_by;
use super::queue::{made_by, DEPENDABOT};
use super::update_type::{detect, UpdateSource, UpdateType};
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

/// Where a merge stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Merge {
    /// The goal is met; `already` when somebody else, or an earlier execution
    /// of the same step, merged it.
    Merged { sha: String, already: bool },
    /// Waiting for checks may still help.
    Pending(String),
    /// Carrier must not merge, or GitHub refused.
    Refused(String),
}

/// Merge if every guard holds and the head commit is green. The head is
/// pinned, so a push after the check refuses the merge instead of merging
/// unchecked code. `refuse` adds a guard that sees the pull request.
async fn attempt(
    client: &Installation,
    writer: &Installation,
    (repo, number): (&Repo, u64),
    policy: &AutoMergePolicy,
    method: Option<MergeMethod>,
    pr: &Value,
    extra_refusal: Option<String>,
) -> ApiResult<Merge> {
    let sha = text(&pr["head"]["sha"]);
    if let Some(why) = policy.pull_refusal(pr) {
        return Ok(Merge::Refused(why));
    }
    if sha.is_empty() {
        return Ok(Merge::Refused("no head commit".into()));
    }
    if let Some(why) = extra_refusal {
        return Ok(Merge::Refused(why));
    }
    let runs = client.check_runs(repo, &sha).await?;
    match Checks::of(&runs, &client.status(repo, &sha, 1).await?) {
        Checks::Green => {}
        Checks::Pending(why) => return Ok(Merge::Pending(why)),
        Checks::Red(why) => return Ok(Merge::Refused(why)),
    }
    let method = method.unwrap_or(policy.merge_method).as_str();
    match writer.merge(repo, number, &sha, method).await {
        Ok(_) => {
            tracing::info!(repo = repo.as_str(), number, sha, "GitHub: merged a pull request");
            Ok(Merge::Merged { sha, already: false })
        }
        Err(error) => Ok(Merge::Refused(error.to_string())),
    }
}

/// One look at a pull request a workflow wants merged. The update type is not
/// a guard here: this is how a workflow merges a major update it made green.
/// `writer` merges, `client` reads.
pub(super) async fn poll(
    client: &Installation,
    writer: &Installation,
    repo: &Repo,
    number: u64,
    policy: &AutoMergePolicy,
    method: Option<MergeMethod>,
) -> ApiResult<Merge> {
    let pr = client.pull(repo, number).await?;
    if pr["merged"] == true {
        return Ok(Merge::Merged { sha: text(&pr["head"]["sha"]), already: true });
    }
    attempt(client, writer, (repo, number), policy, method, &pr, None).await
}

/// The `auto_merge` action of a rule: merge now or not at all.
pub(super) async fn auto_merge(
    client: &Installation,
    repo: &Repo,
    number: u64,
    policy: &GitHubPolicy,
) -> ApiResult<Merge> {
    let pr = client.pull(repo, number).await?;
    let update = Update::of(client, repo, &pr, policy).await;
    // As rules match it (`GitHubEvent::size_for_rules`): what others added to an update was
    // never part of its own size and must not get in on that alone.
    let too_big = policy.auto_merge.update_refusal(update.size.max(update.at_head));
    attempt(client, client, (repo, number), &policy.auto_merge, None, &pr, too_big).await
}

/// What a pull request updates.
struct Update {
    /// Major when unclear.
    size: UpdateType,
    source: UpdateSource,
    /// The size as the head commit alone tells it, whoever made that.
    at_head: UpdateType,
    /// Whether an update of Dependabot has commits that are not Dependabot's
    /// own; `None` when it is no such update, or GitHub did not say.
    is_edited: Option<bool>,
}

impl Update {
    /// Reads the size from Dependabot's own commit, wherever others pushed or
    /// merged on top of it. Without one that GitHub vouches for, the head commit
    /// has to do. Takes one request, a second one only in that case.
    async fn of(client: &Installation, repo: &Repo, pr: &Value, policy: &GitHubPolicy) -> Self {
        let (title, branch) = (text(&pr["title"]), text(&pr["head"]["ref"]));
        let read = |message: &str| detect(&title, &branch, message, &policy.dependabot_groups);
        let message = |commit: &Value| text(&commit["commit"]["message"]);
        let sha = text(&pr["head"]["sha"]);
        let commits = if is_by(pr, DEPENDABOT) { first_commits(client, repo, pr).await } else { Vec::new() };
        let is_own = |commit: &&Value| made_by(commit, DEPENDABOT);
        let own = commits.iter().filter(is_own).map(|commit| read(&message(commit))).max_by_key(|(size, _)| *size);
        let is_complete = pr["commits"].as_u64() == Some(commits.len() as u64);
        let is_edited = (!commits.is_empty()).then(|| !is_complete || !commits.iter().all(|commit| is_own(&commit)));

        let head = match commits.last().filter(|last| !sha.is_empty() && last["sha"] == *sha) {
            Some(head) => message(head),
            // Its commits are more than one page: that it is edited is all there is to know.
            None if own.is_some() || sha.is_empty() => String::new(),
            None => match client.commit(repo, &sha).await {
                Ok(commit) => message(&commit),
                Err(error) => {
                    tracing::info!(repo = repo.as_str(), sha, %error, "could not read the head commit");
                    String::new()
                }
            },
        };
        let at_head = read(&head);
        let (size, source) = own.unwrap_or(at_head);
        Self { size, source, at_head: at_head.0, is_edited }
    }
}

/// The oldest commits of a pull request, up to 100: Dependabot's is the first.
/// None when GitHub does not say.
async fn first_commits(client: &Installation, repo: &Repo, pr: &Value) -> Vec<Value> {
    let path = format!("/repos/{}/pulls/{}/commits?per_page=100", repo.as_str(), pr["number"]);
    match client.get(&path, "listing the commits").await {
        Ok(commits) => items(&commits).to_vec(),
        Err(error) => {
            tracing::warn!(repo = repo.as_str(), number = %pr["number"], %error, "GitHub: could not list the commits");
            Vec::new()
        }
    }
}

/// Add the pull request's author, title, labels and update type to an event
/// that names it only by number. The event's own commit stays its `sha`.
pub(super) async fn enrich(client: &Installation, repo: &Repo, event: &mut GitHubEvent, policy: &GitHubPolicy) {
    let Some(number) = event.pr_number else { return };
    let update = match client.pull(repo, number).await {
        Ok(pr) => {
            let sha = std::mem::take(&mut event.sha);
            event.set_pull_request(&pr);
            if !sha.is_empty() {
                event.sha = sha;
            }
            Some(Update::of(client, repo, &pr, policy).await)
        }
        Err(error) => {
            tracing::warn!(repo = repo.as_str(), number, %error, "GitHub: could not read the pull request");
            None
        }
    };
    event.update_type = Some(update.as_ref().map_or(UpdateType::Major, |update| update.size));
    event.update_type_source = Some(update.as_ref().map_or(UpdateSource::Fallback, |update| update.source));
    event.head_update_type = update.as_ref().map(|update| update.at_head);
    event.pr_edited = update.and_then(|update| update.is_edited);
}

#[cfg(test)]
#[path = "merge_tests.rs"]
mod tests;

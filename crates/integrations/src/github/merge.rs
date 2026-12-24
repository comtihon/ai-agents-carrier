//! Merging pull requests under the guards of the policy.

use carrier_core::Value;

use super::api::{Installation, Repo};
use super::events::GitHubEvent;
use super::policy::{AutoMergePolicy, Checks, GitHubPolicy, MergeMethod};
use super::update_type::{detect, UpdateSource, UpdateType};
use crate::shared::http::ApiResult;
use crate::shared::json::text;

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
    let (update, _) = update_type(client, repo, &pr, policy).await;
    let too_big = policy.auto_merge.update_refusal(update);
    attempt(client, client, (repo, number), &policy.auto_merge, None, &pr, too_big).await
}

/// The size of the update a pull request makes, from its head commit's
/// Dependabot metadata; major when unclear.
async fn update_type(
    client: &Installation,
    repo: &Repo,
    pr: &Value,
    policy: &GitHubPolicy,
) -> (UpdateType, UpdateSource) {
    let sha = text(&pr["head"]["sha"]);
    let mut message = String::new();
    if !sha.is_empty() {
        match client.commit(repo, &sha).await {
            Ok(commit) => message = text(&commit["commit"]["message"]),
            Err(error) => tracing::info!(repo = repo.as_str(), sha, %error, "could not read the head commit"),
        }
    }
    detect(&text(&pr["title"]), &text(&pr["head"]["ref"]), &message, &policy.dependabot_groups)
}

/// Add the pull request's author, title, labels and update type to an event
/// that names it only by number. The event's own commit stays its `sha`.
pub(super) async fn enrich(client: &Installation, repo: &Repo, event: &mut GitHubEvent, policy: &GitHubPolicy) {
    let Some(number) = event.pr_number else { return };
    let (update, source) = match client.pull(repo, number).await {
        Ok(pr) => {
            let sha = std::mem::take(&mut event.sha);
            event.set_pull_request(&pr);
            if !sha.is_empty() {
                event.sha = sha;
            }
            update_type(client, repo, &pr, policy).await
        }
        Err(error) => {
            tracing::warn!(repo = repo.as_str(), number, %error, "GitHub: could not read the pull request");
            (UpdateType::Major, UpdateSource::Fallback)
        }
    };
    event.update_type = Some(update);
    event.update_type_source = Some(source);
}

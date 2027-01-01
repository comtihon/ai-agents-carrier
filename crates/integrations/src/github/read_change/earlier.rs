//! What carrier said about an earlier commit, and what came since.
//!
//! Both are given only when it is certain: a review somebody else wrote or
//! edited is not carrier's, and a diff that leaves out a part nobody reviewed
//! would hide it. In doubt the whole change has to be reviewed again.

use carrier_core::{json, Error, Value};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use reqwest::Method;
use serde::Serialize;

use super::files::masked;
use crate::github::api::{encoded, Installation};
use crate::github::reviews::{self, Pull};
use crate::shared::http::{ApiError, ApiResult};
use crate::shared::json::{items, text};

const PAGE: usize = 100;
/// GitHub lists no more files of a comparison.
const MAX_FILES: usize = 300;
const MAX_COMMITS: usize = 250;
/// Between carrier's look at the base branch and its review.
const MARGIN: Duration = Duration::minutes(1);

/// GitHub's REST API does not tell that somebody edited a review. This needs
/// the same permission as reading the pull request.
const QUERY: &str = "query($review: ID!, $owner: String!, $name: String!, $number: Int!, $since: DateTime!) {
  node(id: $review) { ... on PullRequestReview { lastEditedAt editor { login } } }
  repository(owner: $owner, name: $name) { pullRequest(number: $number) {
    timelineItems(first: 100, since: $since, itemTypes: [
      BASE_REF_CHANGED_EVENT, AUTOMATIC_BASE_CHANGE_SUCCEEDED_EVENT, REVIEW_DISMISSED_EVENT
    ]) {
      pageInfo { hasNextPage }
      nodes { __typename ... on ReviewDismissedEvent { previousReviewState review { id } } }
    }
  } }
}";

/// Why there is no diff since the last review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Gap {
    NoReview,
    /// Somebody else changed carrier's review.
    Edited,
    SameCommit,
    /// The reviewed commit is not in the branch any more.
    Rebased,
    BaseChanged,
    /// The base branch, or another one, was merged into it.
    BaseMerged,
    TooLarge,
    /// GitHub did not say what it takes to know.
    Unknown,
}

/// Carrier's last review.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Previous {
    pub commit: String,
    /// As in `submit_review`.
    pub verdict: Option<&'static str>,
    /// It was taken back.
    pub dismissed: bool,
    pub text: String,
}

impl Previous {
    pub fn heading(&self) -> String {
        let verdict = self.verdict.unwrap_or("not known");
        let dismissed = if self.dismissed { ", taken back since" } else { "" };
        format!("carrier's earlier review of commit {}, verdict {verdict}{dismissed}", self.commit)
    }
}

#[derive(Debug)]
pub(super) struct Earlier {
    pub previous: Option<Previous>,
    /// GitHub's entries of the files that changed since.
    pub since: Result<Vec<Value>, Gap>,
}

/// What happened to the review and the pull request afterwards.
struct History {
    is_edited: bool,
    is_retargeted: bool,
    /// The state of the review before it was dismissed.
    was: Option<String>,
}

fn verdict(state: &str) -> Option<&'static str> {
    Some(match state {
        "APPROVED" => "approve",
        "CHANGES_REQUESTED" => "request_changes",
        "COMMENTED" => "comment",
        _ => return None,
    })
}

/// `None` unless GitHub asks to wait: then the step tries again.
fn unless_limited<T>(answer: ApiResult<T>) -> ApiResult<Option<T>> {
    match answer {
        Ok(answer) => Ok(Some(answer)),
        Err(error) if error.is(429) => Err(error),
        Err(error) => {
            tracing::warn!(%error, "could not find out what changed since the last review");
            Ok(None)
        }
    }
}

/// Carrier's last review of the pull request and what came after it, up to
/// `head`. `slug` is the App whose reviews count.
pub(super) async fn find(pull: &Pull<'_>, slug: &str, head: &str) -> ApiResult<Earlier> {
    let none = |gap| Earlier { previous: None, since: Err(gap) };
    let said = |review: &Value| review["state"] != "PENDING" && !text(&review["body"]).trim().is_empty();
    let reviews = reviews::all_own(pull, &[slug.to_owned()]).await?;
    let Some(review) = reviews.into_iter().rfind(said) else { return Ok(none(Gap::NoReview)) };
    let Some(history) = history(pull, slug, &review).await? else { return Ok(none(Gap::Unknown)) };
    if history.is_edited {
        return Ok(none(Gap::Edited));
    }
    let state = text(&review["state"]);
    let previous = Previous {
        commit: text(&review["commit_id"]),
        verdict: verdict(history.was.as_deref().unwrap_or(&state)),
        dismissed: state == "DISMISSED",
        text: masked(&text(&review["body"])),
    };
    let since = if previous.commit.eq_ignore_ascii_case(head) {
        Err(Gap::SameCommit)
    } else if history.is_retargeted {
        Err(Gap::BaseChanged)
    } else {
        since(pull, &previous.commit, head).await?
    };
    Ok(Earlier { previous: Some(previous), since })
}

async fn history(pull: &Pull<'_>, slug: &str, review: &Value) -> ApiResult<Option<History>> {
    let given = review["submitted_at"].as_str().and_then(|at| at.parse::<DateTime<Utc>>().ok());
    let (Some(given), Some(id)) = (given, review["node_id"].as_str()) else { return Ok(None) };
    let (owner, name) = pull.repo.as_str().split_once('/').unwrap_or_default();
    let variables = json!({
        "review": id, "owner": owner, "name": name, "number": pull.number,
        "since": (given - MARGIN).to_rfc3339_opts(SecondsFormat::Secs, true),
    });
    let Some(answer) = unless_limited(graphql(pull.client, &variables).await)? else { return Ok(None) };
    let (edit, events) = (&answer["node"], &answer["repository"]["pullRequest"]["timelineItems"]);
    // Anything but a clear "nobody" and "that is all" says nothing.
    let is_told = edit.as_object().is_some_and(|edit| edit.contains_key("lastEditedAt"));
    if !is_told || !events["nodes"].is_array() || events["pageInfo"]["hasNextPage"] != false {
        return Ok(None);
    }
    let editor = text(&edit["editor"]["login"]);
    let is_own = editor.trim_end_matches("[bot]").eq_ignore_ascii_case(slug);
    let events = items(&events["nodes"]);
    let dismissal = |event: &&Value| event["__typename"] == "ReviewDismissedEvent" && event["review"]["id"] == id;
    Ok(Some(History {
        is_edited: !edit["lastEditedAt"].is_null() && !is_own,
        is_retargeted: events.iter().any(|event| event["__typename"] != "ReviewDismissedEvent"),
        was: events.iter().rfind(dismissal).map(|event| text(&event["previousReviewState"])),
    }))
}

/// The `data` of the answer to [`QUERY`].
async fn graphql(client: &Installation, variables: &Value) -> ApiResult<Value> {
    // GitHub Enterprise Server has it at /api/graphql, next to /api/v3.
    let is_server = client.tokens.rest().api_url.trim_end_matches('/').ends_with("/v3");
    let path = if is_server { "/../graphql" } else { "/graphql" };
    let body = json!({"query": QUERY, "variables": variables});
    let answer = client.call(Method::POST, path, "reading what happened to the review", Some(body)).await?;
    let errors = items(&answer["errors"]);
    if errors.iter().any(|error| error["type"] == "RATE_LIMITED") {
        let why = "GitHub reading what happened to the review failed: rate limit".to_owned();
        return Err(ApiError { status: Some(429), error: Error::Unavailable(why), wait: None });
    }
    match errors.first() {
        Some(error) => Err(Error::Upstream(format!("GitHub refused the query: {}", text(&error["message"]))).into()),
        None => Ok(answer["data"].clone()),
    }
}

/// The files that differ between `from` and `head`, if that is all that is new
/// in the pull request.
async fn since(pull: &Pull<'_>, from: &str, head: &str) -> ApiResult<Result<Vec<Value>, Gap>> {
    let (mut files, mut commits) = (Vec::new(), 0);
    for page in 1.. {
        let range = format!("{}...{}", encoded(from), encoded(head));
        let path = format!("/repos/{}/compare/{range}?per_page={PAGE}&page={page}", pull.repo.as_str());
        let answer = pull.client.get(&path, "comparing with the reviewed commit").await;
        if answer.as_ref().is_err_and(|error| error.is(404)) {
            return Ok(Err(Gap::Rebased));
        }
        let Some(answer) = unless_limited(answer)? else { return Ok(Err(Gap::Unknown)) };
        if answer["status"] != "ahead" || answer["behind_by"] != 0 {
            return Ok(Err(Gap::Rebased));
        }
        let Some(total) = answer["total_commits"].as_u64() else { return Ok(Err(Gap::Unknown)) };
        if page == 1 {
            // Only the first page has them.
            files = items(&answer["files"]).to_vec();
            if files.len() >= MAX_FILES || total > MAX_COMMITS as u64 {
                return Ok(Err(Gap::TooLarge));
            }
        }
        let batch = items(&answer["commits"]);
        if batch.iter().any(|commit| items(&commit["parents"]).len() != 1) {
            return Ok(Err(Gap::BaseMerged));
        }
        commits += batch.len() as u64;
        if commits >= total {
            break;
        }
        if batch.is_empty() {
            return Ok(Err(Gap::Unknown));
        }
    }
    Ok(Ok(files))
}

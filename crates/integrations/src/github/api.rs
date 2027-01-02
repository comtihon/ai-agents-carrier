//! GitHub REST calls.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::{json, Error, Value};
use carrier_net::HttpClient;
use chrono::Utc;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use reqwest::{Method, RequestBuilder};
use url::Url;

use super::approval::harmless;
use super::tokens::{AppTokens, Scope};
use crate::shared::http::{context, exchange, read_reply, ApiError, ApiResult, Reply};
use crate::shared::json::{cut, items, text};

const API_VERSION: &str = "2022-11-28";
/// A request gets a second more for each such part of its body.
const BYTES_PER_SECOND: usize = 128 << 10;
const PAGE: usize = 100;
const MAX_PAGES: usize = 10;
/// The least GitHub asks for after a rate limit, and longer than any lasts.
const SHORT_WAIT: Duration = Duration::from_secs(60);
const LONG_WAIT: Duration = Duration::from_secs(3700);
/// Tokens are replaced this long before they expire.
pub(super) const REFRESH_BEFORE: Duration = Duration::from_secs(300);

/// A validated `owner/name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo(String);

impl Repo {
    /// Refuses anything that is not exactly an owner and a name, so a template
    /// cannot walk the URL path.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let text = text.trim();
        let allowed = |part: &str| {
            !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        match text.split_once('/') {
            Some((owner, name)) if allowed(owner) && allowed(name) && !text.contains("..") => Ok(Self(text.to_owned())),
            _ => Err(Error::Invalid(format!("not an owner/name repository: '{}'", cut(text, 100)))),
        }
    }

    /// `owner/name`.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub(super) fn encoded(text: &str) -> String {
    utf8_percent_encode(text, NON_ALPHANUMERIC).to_string()
}

fn paged(path: &str, page: usize) -> String {
    let separator = if path.contains('?') { '&' } else { '?' };
    format!("{path}{separator}per_page={PAGE}&page={page}")
}

/// One GitHub API host.
#[derive(Clone)]
pub(super) struct Rest {
    pub http: HttpClient,
    pub api_url: String,
    pub timeout: Duration,
}

impl Rest {
    /// The JSON of a 2xx answer; see [`Self::send`].
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        token: &str,
        what: &str,
        body: Option<&Value>,
    ) -> ApiResult<Value> {
        Ok(self.send(method, path, token, what, body).await?.json())
    }

    /// A 2xx answer. A refusal reports GitHub's short `message` and what it
    /// says about single fields, never the body. An empty `token` sends none.
    async fn send(
        &self,
        method: Method,
        path: &str,
        token: &str,
        what: &str,
        body: Option<&Value>,
    ) -> ApiResult<Reply> {
        let mut request = self.request(method, path, token);
        let mut timeout = self.timeout;
        if let Some(body) = body {
            let body = body.to_string();
            timeout += Duration::from_secs((body.len() / BYTES_PER_SECOND) as u64);
            request = request.header("Content-Type", "application/json").body(body);
        }
        let reply = exchange(&self.http, request, timeout).await;
        let reply = reply.map_err(|e| context(&format!("GitHub {what} failed"), e))?;
        if reply.is_success() {
            return Ok(reply);
        }
        Err(refusal(&reply, what))
    }

    /// Where GitHub redirects a request to. Nothing is sent there.
    pub async fn redirect(&self, path: &str, token: &str, what: &str) -> ApiResult<Url> {
        let request = self.request(Method::GET, path, token).timeout(self.timeout);
        let failed = |e| context(&format!("GitHub {what} failed"), e);
        let response = self.http.send(request).await.map_err(failed)?;
        if response.status().is_redirection() {
            let location = response.headers().get("location").and_then(|location| location.to_str().ok());
            let target = location.and_then(|location| response.url().join(location).ok());
            return target
                .ok_or_else(|| Error::Upstream(format!("GitHub {what} failed: a redirect to nowhere")).into());
        }
        let reply = read_reply(response).await.map_err(failed)?;
        if reply.is_success() {
            return Err(Error::Upstream(format!("GitHub {what} failed: no redirect in the answer")).into());
        }
        Err(refusal(&reply, what))
    }

    fn request(&self, method: Method, path: &str, token: &str) -> RequestBuilder {
        let request = self
            .http
            .request(method, &format!("{}{path}", self.api_url))
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "carrier")
            .header("X-GitHub-Api-Version", API_VERSION);
        if token.is_empty() {
            request
        } else {
            request.bearer_auth(token)
        }
    }
}

/// What GitHub's error answer means.
fn refusal(reply: &Reply, what: &str) -> ApiError {
    let message = said(&reply.json());
    let suffix = if message.is_empty() { String::new() } else { format!(": {message}") };
    let why = format!("GitHub {what} failed: HTTP {}{suffix}", reply.status);
    match limit(reply, &message) {
        Some(wait) => ApiError::limited(wait, why),
        None => ApiError::refused(reply.status, why),
    }
}

/// "Validation Failed" alone helps nobody; `errors` says what is wrong.
fn said(refusal: &Value) -> String {
    let detail = |error: &Value| match text(&error["message"]) {
        message if !message.is_empty() => message,
        _ if error.is_string() => text(error),
        _ => format!("{} {}", text(&error["field"]), text(&error["code"])).trim().to_owned(),
    };
    let details: Vec<String> = items(&refusal["errors"]).iter().map(detail).filter(|d| !d.is_empty()).collect();
    let message = cut(&text(&refusal["message"]), 200);
    if details.is_empty() {
        message
    } else {
        format!("{message} ({})", cut(&details.join("; "), 300))
    }
}

/// How long to wait when the answer is about too many requests. GitHub sends
/// 403 as well for that, with a header or only the text to tell it from a
/// missing permission.
fn limit(reply: &Reply, message: &str) -> Option<Duration> {
    if !matches!(reply.status, 403 | 429) {
        return None;
    }
    let until_reset = |at: i64| Duration::from_secs(u64::try_from(at - Utc::now().timestamp()).unwrap_or_default());
    let named = reply.retry_after.or(reply.exhausted_until.map(until_reset));
    let is_told = reply.status == 429 || message.to_lowercase().contains("rate limit");
    named.or(is_told.then_some(SHORT_WAIT)).map(|wait| wait.clamp(SHORT_WAIT, LONG_WAIT))
}

/// What carrier asks as the App itself.
pub(super) struct AppApi<'a>(pub &'a AppTokens);

impl AppApi<'_> {
    pub async fn app(&self) -> ApiResult<Value> {
        self.0.app_get("/app", "GET /app").await
    }

    pub async fn installations(&self) -> ApiResult<Vec<Value>> {
        let mut all = Vec::new();
        for page in 1..=MAX_PAGES {
            let batch = self.0.app_get(&paged("/app/installations", page), "listing installations").await?;
            all.extend_from_slice(items(&batch));
            if items(&batch).len() < PAGE {
                break;
            }
        }
        Ok(all)
    }

    pub async fn installation(&self, id: u64) -> ApiResult<Value> {
        self.0.app_get(&format!("/app/installations/{id}"), "reading the installation").await
    }
}

/// Between the attempts to open a pull request.
const PULL_WAITS: [Duration; 3] = if cfg!(test) {
    [Duration::from_millis(1); 3]
} else {
    [Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10)]
};

/// A new pull request.
#[derive(Debug, Clone, Default)]
pub struct NewPull {
    /// Title.
    pub title: String,
    /// Branch with the changes.
    pub head: String,
    /// Branch to merge into.
    pub base: String,
    /// Description.
    pub body: String,
    /// Not ready for review yet.
    pub draft: bool,
}

/// Actions in one installation, with its own short-lived token. A refused
/// token is replaced once.
#[derive(Clone)]
pub struct Installation {
    pub(super) tokens: Arc<AppTokens>,
    pub(super) scope: Scope,
}

impl Installation {
    pub(super) async fn token(&self) -> Result<String, Error> {
        self.tokens.token(&self.scope).await
    }

    pub(super) async fn forget_token(&self) {
        self.tokens.invalidate(&self.scope).await;
    }

    pub(super) async fn call(&self, method: Method, path: &str, what: &str, body: Option<Value>) -> ApiResult<Value> {
        Ok(self.send(method, path, what, body).await?.json())
    }

    async fn send(&self, method: Method, path: &str, what: &str, body: Option<Value>) -> ApiResult<Reply> {
        let token = self.token().await?;
        let first = self.tokens.rest().send(method.clone(), path, &token, what, body.as_ref()).await;
        match first {
            Err(error) if error.is(401) => {
                self.forget_token().await;
                let token = self.token().await?;
                self.tokens.rest().send(method, path, &token, what, body.as_ref()).await
            }
            other => other,
        }
    }

    pub(super) async fn get(&self, path: &str, what: &str) -> ApiResult<Value> {
        self.call(Method::GET, path, what, None).await
    }

    /// With the number of the last page, if GitHub names a later one.
    pub(super) async fn get_page(&self, path: &str, what: &str) -> ApiResult<(Value, Option<usize>)> {
        let reply = self.send(Method::GET, path, what, None).await?;
        Ok((reply.json(), reply.last_page))
    }

    /// The repositories the installation covers.
    pub async fn repositories(&self) -> ApiResult<Vec<Value>> {
        let mut all = Vec::new();
        for page in 1..=MAX_PAGES {
            let path = paged("/installation/repositories", page);
            let answer = self.get(&path, "listing the installation's repositories").await?;
            let batch = items(&answer["repositories"]);
            all.extend_from_slice(batch);
            if batch.len() < PAGE {
                break;
            }
        }
        Ok(all)
    }

    /// A pull request.
    pub async fn pull(&self, repo: &Repo, number: u64) -> ApiResult<Value> {
        self.get(&format!("/repos/{}/pulls/{number}", repo.0), "reading the pull request").await
    }

    /// A commit.
    pub async fn commit(&self, repo: &Repo, sha: &str) -> ApiResult<Value> {
        self.get(&format!("/repos/{}/commits/{}", repo.0, encoded(sha)), "reading the commit").await
    }

    /// The latest check runs of a commit. A cancelled one that a newer run of
    /// the same check replaced says nothing about the commit and is left out.
    pub async fn check_runs(&self, repo: &Repo, sha: &str) -> ApiResult<Vec<Value>> {
        let path = format!("/repos/{}/commits/{}/check-runs?filter=latest", repo.0, encoded(sha));
        let mut runs = Vec::new();
        for page in 1..=MAX_PAGES {
            let answer = self.get(&paged(&path, page), "listing check runs").await?;
            let batch = items(&answer["check_runs"]);
            runs.extend_from_slice(batch);
            if batch.len() < PAGE {
                break;
            }
        }
        Ok(without_superseded(runs))
    }

    /// One page of a commit's combined status.
    pub async fn status(&self, repo: &Repo, sha: &str, page: usize) -> ApiResult<Value> {
        let path = format!("/repos/{}/commits/{}/status", repo.0, encoded(sha));
        self.get(&paged(&path, page), "reading the commit status").await
    }

    /// Merge at exactly `sha`: GitHub refuses if the head moved since.
    pub async fn merge(&self, repo: &Repo, number: u64, sha: &str, method: &str) -> ApiResult<Value> {
        let body = json!({"sha": sha, "merge_method": method});
        let path = format!("/repos/{}/pulls/{number}/merge", repo.0);
        self.call(Method::PUT, &path, "merging the pull request", Some(body)).await
    }

    /// An issue; a pull request is one too.
    pub async fn issue(&self, repo: &Repo, number: u64) -> ApiResult<Value> {
        self.get(&format!("/repos/{}/issues/{number}", repo.0), "reading the issue").await
    }

    /// Comment on an issue or pull request. Whatever `body` says, it is no
    /// approval.
    pub async fn comment(&self, repo: &Repo, number: u64, body: &str) -> ApiResult<Value> {
        let path = format!("/repos/{}/issues/{number}/comments", repo.0);
        self.call(Method::POST, &path, "commenting", Some(json!({"body": harmless(body)}))).await
    }

    /// Add labels; the issue's labels afterwards.
    pub async fn add_labels(&self, repo: &Repo, number: u64, labels: &[String]) -> ApiResult<Value> {
        let path = format!("/repos/{}/issues/{number}/labels", repo.0);
        self.call(Method::POST, &path, "adding labels", Some(json!({"labels": labels}))).await
    }

    /// Remove a label; `false` when it was not there.
    pub async fn remove_label(&self, repo: &Repo, number: u64, label: &str) -> ApiResult<bool> {
        let path = format!("/repos/{}/issues/{number}/labels/{}", repo.0, encoded(label));
        match self.call(Method::DELETE, &path, "removing a label", None).await {
            Ok(_) => Ok(true),
            Err(error) if error.is(404) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Open pull requests.
    pub async fn open_pulls(&self, repo: &Repo) -> ApiResult<Vec<Value>> {
        let path = format!("/repos/{}/pulls?state=open", repo.0);
        let mut pulls = Vec::new();
        for page in 1..=MAX_PAGES {
            let batch = self.get(&paged(&path, page), "listing pull requests").await?;
            pulls.extend_from_slice(items(&batch));
            if items(&batch).len() < PAGE {
                break;
            }
        }
        Ok(pulls)
    }

    /// The commit a branch points to.
    pub async fn branch_sha(&self, repo: &Repo, branch: &str) -> ApiResult<String> {
        let branch: Vec<_> = branch.split('/').map(encoded).collect();
        let path = format!("/repos/{}/git/ref/heads/{}", repo.0, branch.join("/"));
        Ok(text(&self.get(&path, "reading the branch").await?["object"]["sha"]))
    }

    /// The branches that begin with `prefix`, with the commits they point to.
    pub async fn branches_like(&self, repo: &Repo, prefix: &str) -> ApiResult<Vec<(String, String)>> {
        let prefix: Vec<_> = prefix.split('/').map(encoded).collect();
        let path = format!("/repos/{}/git/matching-refs/heads/{}", repo.0, prefix.join("/"));
        let found = self.get(&path, "listing branches").await?;
        let branch = |entry: &Value| {
            Some((entry["ref"].as_str()?.strip_prefix("refs/heads/")?.to_owned(), text(&entry["object"]["sha"])))
        };
        Ok(items(&found).iter().filter_map(branch).collect())
    }

    /// Delete a branch.
    pub async fn delete_branch(&self, repo: &Repo, branch: &str) -> ApiResult<()> {
        let branch: Vec<_> = branch.split('/').map(encoded).collect();
        let path = format!("/repos/{}/git/refs/heads/{}", repo.0, branch.join("/"));
        self.call(Method::DELETE, &path, "deleting the branch", None).await.map(drop)
    }

    /// Create a branch at `sha`.
    pub async fn create_branch(&self, repo: &Repo, branch: &str, sha: &str) -> ApiResult<Value> {
        let body = json!({"ref": format!("refs/heads/{branch}"), "sha": sha});
        self.call(Method::POST, &format!("/repos/{}/git/refs", repo.0), "creating the branch", Some(body)).await
    }

    /// Open a pull request. GitHub may not know a branch yet that was created
    /// a moment ago, so a refusal is not believed at once.
    pub async fn create_pull(&self, repo: &Repo, pull: &NewPull) -> ApiResult<Value> {
        let body = json!({
            "title": pull.title, "head": pull.head, "base": pull.base, "body": pull.body, "draft": pull.draft,
        });
        let path = format!("/repos/{}/pulls", repo.0);
        let mut waits = PULL_WAITS.into_iter();
        loop {
            let opened = self.call(Method::POST, &path, "creating the pull request", Some(body.clone())).await;
            match opened {
                Err(error) if error.is(422) && !error.to_string().contains("already exists") => match waits.next() {
                    Some(wait) => tokio::time::sleep(wait).await,
                    None => return Err(error),
                },
                opened => return opened,
            }
        }
    }

    /// Change the fields of `change`, such as `state`.
    pub(super) async fn edit_pull(&self, repo: &Repo, number: u64, change: Value) -> ApiResult<()> {
        let path = format!("/repos/{}/pulls/{number}", repo.0);
        self.call(Method::PATCH, &path, "editing the pull request", Some(change)).await.map(drop)
    }
}

/// Exchange the one-time code of the manifest flow for the new App's
/// credentials. The code is the only authentication. Nothing of the answer may
/// be logged.
pub(super) async fn convert_manifest(rest: &Rest, code: &str) -> ApiResult<Value> {
    let code = code.trim();
    let valid = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    if code.is_empty() || code.len() > 200 || !code.chars().all(valid) {
        return Err(Error::BadRequest("not a GitHub manifest code".into()).into());
    }
    let path = format!("/app-manifests/{code}/conversions");
    rest.call(Method::POST, &path, "", "converting the App manifest code", None).await
}

/// Whether the user who just installed the App can see the installation. The
/// user token is used for this one check and dropped.
pub(super) async fn user_sees_installation(
    rest: &Rest,
    web_url: &str,
    (client_id, client_secret): (&str, &str),
    code: &str,
    installation: u64,
) -> Result<bool, Error> {
    let form = [("client_id", client_id), ("client_secret", client_secret), ("code", code)];
    let request = rest.http.request(Method::POST, &format!("{web_url}/login/oauth/access_token"));
    let request = request.header("Accept", "application/json").form(&form);
    let reply = exchange(&rest.http, request, rest.timeout).await?;
    let token = text(&reply.json()["access_token"]);
    if !reply.is_success() || token.is_empty() {
        return Ok(false);
    }
    for page in 1..=MAX_PAGES {
        let path = paged("/user/installations", page);
        let listed = rest.call(Method::GET, &path, &token, "listing the user's installations", None).await;
        let Ok(listed) = listed else { return Ok(false) };
        let batch = items(&listed["installations"]);
        if batch.iter().any(|i| i["id"].as_u64() == Some(installation)) {
            return Ok(true);
        }
        if batch.len() < PAGE {
            break;
        }
    }
    Ok(false)
}

/// GitHub lists the latest run per suite, and every workflow run has its own:
/// after `cancel-in-progress` the cancelled checks stay next to the new ones.
fn without_superseded(runs: Vec<Value>) -> Vec<Value> {
    let key = |run: &Value| (text(&run["app"]["slug"]), text(&run["name"]));
    let id = |run: &Value| run["id"].as_u64().unwrap_or_default();
    let mut newest = std::collections::HashMap::new();
    for run in &runs {
        let latest = newest.entry(key(run)).or_insert(0);
        *latest = id(run).max(*latest);
    }
    runs.into_iter().filter(|run| run["conclusion"] != "cancelled" || id(run) >= newest[&key(run)]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::clients;

    /// GitHub sends 403 for a rate limit and for a missing permission.
    #[tokio::test]
    async fn a_rate_limit_is_no_missing_permission() {
        let reset = (Utc::now().timestamp() + 600).to_string();
        for (status, headers, message, waits) in [
            (403, vec![("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", reset.as_str())], "", Some(500..=600)),
            (403, vec![("retry-after", "120")], "", Some(120..=120)),
            (403, vec![], "You have exceeded a secondary rate limit.", Some(60..=60)),
            (429, vec![], "", Some(60..=60)),
            (403, vec![("x-ratelimit-remaining", "7"), ("x-ratelimit-reset", reset.as_str())], "No.", None),
            (404, vec![("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", reset.as_str())], "", None),
        ] {
            let server = wiremock::MockServer::start().await;
            let answer = wiremock::ResponseTemplate::new(status).set_body_json(json!({"message": message}));
            let answer = headers.iter().fold(answer, |answer, (name, value)| answer.insert_header(*name, *value));
            wiremock::Mock::given(wiremock::matchers::any()).respond_with(answer).mount(&server).await;
            let rest = Rest { http: clients().trusted, api_url: server.uri(), timeout: Duration::from_secs(5) };
            let error = rest.call(Method::GET, "/x", "", "asking", None).await.unwrap_err();
            let Some(expected) = waits else {
                assert!(error.is(status) && error.wait.is_none() && !error.error.is_transient(), "{error:?}");
                continue;
            };
            assert!(error.wait.is_some_and(|wait| expected.contains(&wait.as_secs())), "{error:?}");
            assert!(error.error.is_transient() && !error.is(403), "{error:?}");
        }
    }
}

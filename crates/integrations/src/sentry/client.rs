//! The part of Sentry's REST API carrier uses.

use std::fmt;
use std::time::Duration;

use carrier_core::{json, Error, Result, Value};
use carrier_net::HttpClient;
use reqwest::Method;

use crate::shared::http::{exchange, ApiError, ApiResult};
use crate::shared::json::cut;

/// What an issue can be set to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueStatus {
    /// Fixed.
    Resolved,
    /// Fixed with the next release.
    ResolvedInNextRelease,
    /// Open.
    Unresolved,
    /// Archived.
    Ignored,
}

impl IssueStatus {
    const ALL: [Self; 4] = [Self::Resolved, Self::ResolvedInNextRelease, Self::Unresolved, Self::Ignored];

    fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::ResolvedInNextRelease => "resolvedInNextRelease",
            Self::Unresolved => "unresolved",
            Self::Ignored => "ignored",
        }
    }

    /// The status called `name`.
    pub fn parse(name: &str) -> Result<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == name).ok_or_else(|| {
            let known = Self::ALL.map(Self::as_str).join(", ");
            Error::Invalid(format!("unknown Sentry issue status '{}'; one of {known}", cut(name, 70)))
        })
    }
}

impl fmt::Display for IssueStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `value` when it can be one segment of a URL path.
fn segment(value: &str, upper_case: bool) -> Option<&str> {
    let value = value.trim();
    let alphanumeric = |c: char| c.is_ascii_digit() || c.is_ascii_lowercase() || (upper_case && c.is_ascii_uppercase());
    let valid = value.len() <= 64
        && value.starts_with(alphanumeric)
        && value.chars().all(|c| alphanumeric(c) || c == '_' || c == '-');
    valid.then_some(value)
}

/// Check the slug of an organization.
pub(super) fn organization(slug: &str) -> Result<String> {
    let slug = segment(slug, false).ok_or_else(|| Error::Invalid("invalid Sentry organization slug".into()))?;
    Ok(slug.to_owned())
}

/// Calls to one organization. The token never leaves this type.
#[derive(Clone)]
pub struct SentryClient {
    pub(super) http: HttpClient,
    pub(super) base_url: String,
    pub(super) organization: String,
    pub(super) token: String,
    pub(super) timeout: Duration,
}

impl SentryClient {
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> ApiResult<Value> {
        let url = format!("{}/api/0/organizations/{}{path}", self.base_url, self.organization);
        let mut request = self.http.request(method.clone(), &url).bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let reply = exchange(&self.http, request, self.timeout)
            .await
            .map_err(|e| crate::shared::http::context("Sentry unreachable", e))?;
        if !reply.is_success() {
            let message = format!("Sentry answered {} to {method} {path}: {}", reply.status, reply.excerpt(300));
            return Err(ApiError::refused(reply.status, message.trim_end_matches([':', ' ']).to_owned()));
        }
        Ok(match reply.json() {
            Value::Null if reply.body.is_empty() => json!({}),
            Value::Null => json!({"text": reply.excerpt(2000)}),
            answer => answer,
        })
    }

    async fn issue_call(&self, method: Method, issue: &str, path: &str, body: Option<Value>) -> Result<Value> {
        let issue = segment(issue, true)
            .ok_or_else(|| Error::Invalid(format!("invalid Sentry issue id '{}'", cut(issue, 70))))?;
        Ok(self.call(method, &format!("/issues/{issue}/{path}"), body).await?)
    }

    pub(super) async fn organization_details(&self) -> ApiResult<Value> {
        self.call(Method::GET, "/", None).await
    }

    /// The issue; `issue` is its number or short id.
    pub async fn issue(&self, issue: &str) -> Result<Value> {
        self.issue_call(Method::GET, issue, "", None).await
    }

    /// Its latest event, with the stack trace.
    pub async fn latest_event(&self, issue: &str) -> Result<Value> {
        self.issue_call(Method::GET, issue, "events/latest/", None).await
    }

    /// Change its status.
    pub async fn set_status(&self, issue: &str, status: IssueStatus) -> Result<Value> {
        self.issue_call(Method::PUT, issue, "", Some(json!({"status": status.as_str()}))).await
    }

    /// Assign it to a username, an email, `user:<id>` or `team:<id>`; an empty
    /// assignee unassigns.
    pub async fn assign(&self, issue: &str, assignee: &str) -> Result<Value> {
        self.issue_call(Method::PUT, issue, "", Some(json!({"assignedTo": assignee}))).await
    }

    /// Comment on it.
    pub async fn comment(&self, issue: &str, text: &str) -> Result<Value> {
        if text.trim().is_empty() {
            return Err(Error::Invalid("a Sentry comment needs text".into()));
        }
        self.issue_call(Method::POST, issue, "comments/", Some(json!({"text": text}))).await
    }
}

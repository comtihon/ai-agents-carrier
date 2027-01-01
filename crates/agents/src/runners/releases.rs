//! Makes new acp-web-proxy releases the default, as the maintenance job
//! `runners.proxy_release`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::MaintenanceJob;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};

use super::ProxyUpdates;
use crate::model::ProxyRef;

const STATE: &str = "setting:proxy_release_watch";
const WATCHER: &str = "release-watcher";

/// Which releases are taken without a person.
#[derive(Debug, Clone)]
pub struct ReleasePolicy {
    pub enabled: bool,
    /// Follow the builds of its `staging` branch instead of the releases.
    pub staging: bool,
    /// How old a release must be, so that a bad one can be pulled first.
    pub soak: Duration,
    /// Only releases published by one of `bot_logins`, that is by the release
    /// workflow and not by hand.
    pub require_bot: bool,
    pub bot_logins: Vec<String>,
}

/// Looks for a new release. A release is applied once: a default moved back by
/// a person stays until the next one.
pub struct ReleaseWatch {
    updates: Arc<ProxyUpdates>,
    pub policy: ReleasePolicy,
}

/// `vX.Y.Z`, or `vX.Y.Z-staging.N`, which comes before the release of that number.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Version([u64; 3], u64);

impl Version {
    const RELEASE: u64 = u64::MAX;

    fn of(tag: &str) -> Option<Self> {
        let number = |p: &str| p.parse().ok().filter(|_| p.bytes().all(|b| b.is_ascii_digit()));
        let (release, build) = match tag.strip_prefix('v')?.split_once("-staging.") {
            Some((release, build)) => (release, number(build)?),
            None => (tag.strip_prefix('v')?, Self::RELEASE),
        };
        let mut parts = release.split('.').map(number);
        let version = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some(Self(version, build))
    }

    const fn is_staging(self) -> bool {
        self.1 != Self::RELEASE
    }
}

impl ReleaseWatch {
    pub fn new(updates: Arc<ProxyUpdates>, policy: ReleasePolicy) -> Self {
        Self { updates, policy }
    }

    /// The outcome of the last check.
    pub async fn status(&self) -> Result<Option<Value>> {
        self.updates.setting(STATE).await
    }

    /// Check once and store the outcome. `fresh`: ask GitHub even when it said
    /// "unchanged" last time.
    pub async fn check(&self, now: DateTime<Utc>, fresh: bool) -> Result<Value> {
        if !self.policy.enabled {
            return Err(Error::Conflict("Runner auto-update is turned off (PROXY_AUTO_UPDATE_ENABLED)".into()));
        }
        let mut state = self.status().await?.and_then(|s| s.as_object().cloned()).unwrap_or_default();
        let (result, message) = match self.decide(&mut state, now, fresh).await? {
            Ok(outcome) => outcome,
            Err(problem) => {
                tracing::warn!(problem, "check for a new runner release failed");
                ("error", problem)
            }
        };
        state.extend([
            ("checked_at".to_owned(), json!(now)),
            ("result".to_owned(), json!(result)),
            ("message".to_owned(), json!(message)),
        ]);
        let state = Value::Object(state);
        self.updates.set_setting(STATE, state.clone()).await?;
        Ok(state)
    }

    /// Where GitHub tells the newest build of the channel.
    const fn path(&self) -> &'static str {
        if self.policy.staging {
            "releases?per_page=50"
        } else {
            "releases/latest"
        }
    }

    /// The build in GitHub's answer to [`Self::path`]; null when there is none.
    fn newest(&self, answer: Value) -> Value {
        let Value::Array(mut releases) = answer else { return answer };
        let staging = |release: &Value| {
            let version = Version::of(release["tag_name"].as_str()?)?;
            (version.is_staging() && release["draft"] != true).then_some(version)
        };
        let newest = (0..releases.len()).filter(|&i| staging(&releases[i]).is_some());
        newest.max_by_key(|&i| staging(&releases[i])).map_or(Value::Null, |i| releases.swap_remove(i))
    }

    /// Result and message; the inner error is a problem worth telling.
    async fn decide(
        &self,
        state: &mut Object,
        now: DateTime<Utc>,
        fresh: bool,
    ) -> Result<Result<(&'static str, String), String>> {
        let repository = &self.updates.repository;
        let path = self.path();
        // Another channel now: what GitHub said about the last one is no answer.
        let fresh = fresh || state.get("path").is_none_or(|last| last != path);
        let known = state.get("release").is_some_and(Value::is_object) && !fresh;
        let etag = state.get("etag").and_then(Value::as_str).filter(|_| known).map(str::to_owned);
        let answer = match self.updates.github(path, etag.as_deref()).await {
            Ok(answer) => answer,
            Err(error) => return Ok(Err(format!("could not reach GitHub: {error}"))),
        };
        match answer.status().as_u16() {
            404 => return Ok(Ok(("no_release", format!("{repository} has no published release")))),
            304 => {}
            200 => {
                let etag = answer.headers().get("etag").and_then(|v| v.to_str().ok()).map(str::to_owned);
                let found = self.newest(answer.json().await.unwrap_or_default());
                state.insert("path".into(), json!(path));
                state.insert("etag".into(), json!(etag));
                state.insert(
                    "release".into(),
                    json!({
                        "tag": found["tag_name"].as_str().unwrap_or_default(),
                        "draft": found["draft"] == true,
                        "prerelease": found["prerelease"] == true,
                        "author": found["author"]["login"].as_str().unwrap_or_default(),
                        "published_at": found["published_at"],
                        "url": found["html_url"],
                    }),
                );
            }
            status => return Ok(Err(format!("GitHub answered {status}"))),
        }
        let release = state.get("release").cloned().unwrap_or_default();
        let tag = release["tag"].as_str().unwrap_or_default();
        if self.policy.staging && tag.is_empty() {
            return Ok(Ok(("no_release", format!("{repository} has no staging build among its last releases"))));
        }
        if release["draft"] == true || (release["prerelease"] == true && !self.policy.staging) {
            return Ok(Ok(("skipped", format!("{tag} is a draft or pre-release"))));
        }
        let Some(new) = Version::of(tag).filter(|version| version.is_staging() == self.policy.staging) else {
            return Ok(Ok(("skipped", format!("'{tag}' is not a plain vX.Y.Z release"))));
        };
        let author = release["author"].as_str().filter(|a| !a.is_empty()).unwrap_or("unknown");
        if self.policy.require_bot && !self.policy.bot_logins.iter().any(|login| login == author) {
            return Ok(Ok(("skipped", format!("{tag} was published by {author}, not the release workflow"))));
        }
        if state.get("applied_tag").and_then(Value::as_str) == Some(tag) {
            return Ok(Ok(("current", format!("{tag} was already applied"))));
        }
        let default = self.updates.default_release().await?;
        if let Some(default) = &default {
            if Version::of(&default.tag).unwrap_or_default() >= new {
                return Ok(Ok(("current", format!("the default is {}; {tag} is not newer", default.tag))));
            }
        }
        let published = release["published_at"].as_str().and_then(|t| t.parse::<DateTime<Utc>>().ok());
        let ready = published.unwrap_or(now) + self.policy.soak;
        if ready > now {
            state.insert("ready_at".into(), json!(ready));
            return Ok(Ok(("soaking", format!("{tag} is taken after {}", ready.to_rfc3339()))));
        }
        let sha = match self.updates.resolve(tag, None).await {
            Ok((_, sha)) => sha,
            Err(error) => return Ok(Err(error.to_string())),
        };
        let target = ProxyRef { tag: tag.into(), sha: sha.clone(), set_by: Some(WATCHER.into()), set_at: Some(now) };
        let Some(asked) = self.updates.replace_default(default.as_ref(), &target).await? else {
            return Ok(Ok(("current", "the default was changed during the check; nothing done".into())));
        };
        state.extend([
            ("applied_tag".to_owned(), json!(tag)),
            ("applied_at".to_owned(), json!(now)),
            ("asked".to_owned(), json!(asked)),
        ]);
        Ok(Ok(("applied", format!("default set to {tag} ({sha})"))))
    }
}

#[async_trait]
impl MaintenanceJob for ReleaseWatch {
    fn name(&self) -> &'static str {
        "runners.proxy_release"
    }

    fn description(&self) -> &'static str {
        "Make a new acp-web-proxy release the default of connected machines"
    }

    async fn run(&self, _: Object) -> Result<Value> {
        if !self.policy.enabled {
            return Ok(json!({ "result": "disabled" }));
        }
        self.check(Utc::now(), false).await
    }
}

//! Which acp-web-proxy release each machine runs, and asking it to move.
//!
//! Carrier names a release: a tag pinned to its commit, per machine or as the
//! default for those that follow it. The machine decides whether it accepts,
//! installs only from its own configured source, and rolls back by itself.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use carrier_core::model::Document;
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Result, Value};
use carrier_net::HttpClient;
use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::{CallError, RunnerHub};
use crate::model::{edit, edit_or_insert, ProxyRef, Runner, UpdateState, UpdateStatus};
use crate::text::{clip, pattern};

static TAG: LazyLock<Regex> = LazyLock::new(|| pattern(r"^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$"));

const DEFAULT_PROXY: &str = "default_proxy";
/// How soon after it connected a machine tells how its last update went.
const REPORTS_WITHIN: Duration = Duration::from_secs(15);

pub(super) fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A value that concerns all machines.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunnerSetting {
    pub id: String,
    #[serde(default)]
    pub value: Value,
}

impl Document for RunnerSetting {
    const COLLECTION: &'static str = "acp_runner_settings";
    const KIND: &'static str = "runner setting";
    fn id(&self) -> &str {
        &self.id
    }
}

impl UpdateState {
    /// Nothing more will come from the machine for that release.
    const fn is_final(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Refused | Self::Unsupported)
    }
}

/// See the module documentation.
pub struct ProxyUpdates {
    hub: Arc<RunnerHub>,
    settings: Arc<dyn Repository<RunnerSetting>>,
    github: HttpClient,
    pub(super) api: String,
    /// `owner/name` of acp-web-proxy.
    pub(super) repository: String,
}

impl ProxyUpdates {
    pub fn new(
        hub: Arc<RunnerHub>,
        settings: Arc<dyn Repository<RunnerSetting>>,
        github: HttpClient,
        repository: &str,
    ) -> Self {
        Self { hub, settings, github, api: "https://api.github.com".into(), repository: repository.into() }
    }

    pub(super) async fn setting(&self, id: &str) -> Result<Option<Value>> {
        Ok(self.settings.get(id).await?.map(|s| s.value).filter(|v| !v.is_null()))
    }

    pub(super) async fn set_setting(&self, id: &str, value: Value) -> Result<()> {
        self.settings.put(&RunnerSetting { id: id.into(), value }).await
    }

    /// The release of machines that have none of their own.
    pub async fn default_release(&self) -> Result<Option<ProxyRef>> {
        Ok(self.setting(DEFAULT_PROXY).await?.and_then(|v| serde_json::from_value(v).ok()))
    }

    /// GitHub's answer to `GET /repos/{repository}/{path}`.
    pub(super) async fn github(&self, path: &str, etag: Option<&str>) -> Result<reqwest::Response> {
        let url = format!("{}/repos/{}/{path}", self.api, self.repository);
        let mut request = self
            .github
            .request(reqwest::Method::GET, &url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "ai-agents-carrier");
        if let Some(etag) = etag {
            request = request.header("If-None-Match", etag);
        }
        self.github.send(request).await
    }

    /// A release tag and the commit it names; looked up on GitHub without one.
    pub async fn resolve(&self, tag: &str, sha: Option<&str>) -> Result<(String, String)> {
        let tag = tag.trim();
        if !TAG.is_match(tag) {
            let why = format!("ref must be a release tag like v1.2.3 (branches are not allowed), got '{tag}'");
            return Err(Error::BadRequest(why));
        }
        if let Some(sha) = sha.filter(|s| !s.is_empty()) {
            let sha = sha.trim().to_lowercase();
            return if is_commit(&sha) {
                Ok((tag.into(), sha))
            } else {
                Err(Error::BadRequest("sha must be a full 40-character commit".into()))
            };
        }
        let answer = self.github(&format!("commits/{tag}"), None).await;
        let answer =
            answer.map_err(|e| Error::BadRequest(format!("could not look up {tag} on GitHub ({e}); pass sha")))?;
        match answer.status().as_u16() {
            200 => {}
            404 | 422 => return Err(Error::BadRequest(format!("{} has no tag {tag}", self.repository))),
            status => return Err(Error::BadRequest(format!("GitHub answered {status} for {tag}; pass sha"))),
        }
        let commit: Value = answer.json().await.unwrap_or_default();
        match commit["sha"].as_str().filter(|sha| is_commit(sha)) {
            Some(sha) => Ok((tag.into(), sha.into())),
            None => Err(Error::BadRequest(format!("GitHub returned no commit for {tag}"))),
        }
    }

    /// The release `runner` should run. Its own one wins; the default counts
    /// only while it follows it.
    fn target<'a>(runner: &'a Runner, default: Option<&'a ProxyRef>) -> Option<&'a ProxyRef> {
        runner.desired_proxy.as_ref().or_else(|| default.filter(|_| runner.proxy_auto_update))
    }

    /// The version fields of a runner in responses.
    pub fn summary(runner: &Runner, default: Option<&ProxyRef>) -> Value {
        let target = Self::target(runner, default);
        let source = if runner.desired_proxy.is_some() { "runner" } else { "default" };
        json!({
            "version": runner.version,
            "commit": runner.commit,
            "auto_update": runner.proxy_auto_update,
            "target": target.map(|t| json!({ "ref": t.tag, "sha": t.sha, "source": source })),
            "up_to_date": target.filter(|_| !runner.commit.is_empty()).map(|t| t.sha == runner.commit),
            "updates": runner.updates,
            "update_status": runner.update_status,
        })
    }

    async fn set_status(&self, runner_id: &str, status: UpdateStatus) -> Result<()> {
        let change = |runner: &mut Runner| {
            runner.update_status = Some(status.clone());
            true
        };
        edit(&*self.hub.runners, runner_id, change).await.map(drop)
    }

    /// Ask a machine to move to its release; what came of it, in words.
    /// `force`: ask again although it failed on this very build.
    pub async fn ask(&self, runner_id: &str, force: bool) -> Result<String> {
        let Some(runner) = self.hub.runners.get(runner_id).await? else { return Ok("unknown runner".into()) };
        let default = self.default_release().await?;
        let Some(target) = Self::target(&runner, default.as_ref()) else { return Ok("no target version".into()) };
        let status = |state: UpdateState, error: Option<String>| UpdateStatus {
            state,
            tag: Some(target.tag.clone()),
            sha: Some(target.sha.clone()),
            error: error.map(|e| clip(&e, 1000).to_owned()),
            updated_at: Some(Utc::now()),
            from_commit: Some(runner.commit.clone()).filter(|c| !c.is_empty()),
        };
        let last = runner.update_status.as_ref().filter(|s| s.sha.as_ref() == Some(&target.sha));
        if runner.commit == target.sha {
            if last.is_some_and(|s| s.state != UpdateState::Done) {
                self.set_status(runner_id, UpdateStatus { from_commit: None, ..status(UpdateState::Done, None) })
                    .await?;
            }
            return Ok("up to date".into());
        }
        if runner.updates.as_ref().is_some_and(|u| u.mode != "carrier") {
            let why = "updates are turned off on this machine";
            self.set_status(runner_id, status(UpdateState::Refused, Some(why.into()))).await?;
            return Ok("updates off on the machine".into());
        }
        let here = status(UpdateState::Requested, None);
        if let Some(last) = last.filter(|s| !force && s.from_commit == here.from_commit) {
            // Its owner has turned updates on since it refused.
            let allowed = runner.updates.as_ref().is_some_and(|u| u.mode == "carrier" && u.supervised);
            let settled = last.state != UpdateState::Refused || !allowed;
            if last.state.is_final() && last.state != UpdateState::Done && settled {
                return Ok(format!("not asked again ({})", name(last.state)));
            }
        }
        if !self.hub.is_here(runner_id) {
            let why = "runner offline; asked when it connects";
            self.set_status(runner_id, status(UpdateState::Requested, Some(why.into()))).await?;
            return Ok("offline; asked when it connects".into());
        }
        self.set_status(runner_id, here).await?;
        let (state, error, outcome) =
            match self.hub.call(runner_id, "_proxy/update", json!({ "ref": target.tag, "sha": target.sha })).await {
                Err(CallError::Offline) => return Ok("offline; asked when it connects".into()),
                Err(CallError::TimedOut) => {
                    let why = "the runner did not answer the update request".to_owned();
                    (UpdateState::Failed, Some(why), "no answer".to_owned())
                }
                Err(CallError::Refused(why)) if why.contains("unknown method") => {
                    let why =
                    "this acp-web-proxy version cannot update itself; run `acp-web-proxy install` on the machine once";
                    (UpdateState::Unsupported, Some(why.to_owned()), "unsupported".to_owned())
                }
                Err(CallError::Refused(why)) => (UpdateState::Failed, Some(why.clone()), format!("failed: {why}")),
                Ok(answer) => {
                    let accepted = answer["accepted"] == true;
                    let default = if accepted { UpdateState::Accepted } else { UpdateState::Refused };
                    let state = serde_json::from_value(answer["state"].clone()).unwrap_or(default);
                    let reason = answer["reason"].as_str().filter(|_| state.is_final() || !accepted);
                    (state, reason.map(str::to_owned), name(state))
                }
            };
        let status = status(state, error);
        let change = |runner: &mut Runner| {
            // The machine may have reported progress before its answer got here.
            let first = runner.update_status.as_ref().is_none_or(|s| s.state == UpdateState::Requested);
            if first {
                runner.update_status = Some(status.clone());
            }
            first
        };
        edit(&*self.hub.runners, runner_id, change).await?;
        Ok(outcome)
    }

    /// [`Self::ask`] for a machine that just connected.
    pub(super) async fn ask_connected(&self, runner_id: &str) {
        // It went to try a new build. Asked again before it reports that this
        // one failed, it would try the same one for ever.
        let restarting = |r: Runner| r.update_status.is_some_and(|s| s.state == UpdateState::Restarting);
        if self.hub.runners.get(runner_id).await.is_ok_and(|runner| runner.is_some_and(restarting)) {
            tokio::time::sleep(REPORTS_WITHIN).await;
        }
        match self.ask(runner_id, false).await {
            Ok(outcome) if outcome == "no target version" || outcome == "up to date" => {}
            Ok(outcome) => tracing::info!(runner_id, outcome, "runner update"),
            Err(error) => tracing::warn!(runner_id, %error, "could not ask a runner to update"),
        }
    }

    /// A machine's `_proxy/update_status`.
    pub(super) async fn record(&self, runner_id: &str, params: &Value) -> Result<()> {
        let Ok(state) = serde_json::from_value::<UpdateState>(params["state"].clone()) else { return Ok(()) };
        let text = |key: &str, max| params[key].as_str().filter(|s| !s.is_empty()).map(|s| clip(s, max).to_owned());
        let change = |runner: &mut Runner| {
            runner.update_status = Some(UpdateStatus {
                state,
                tag: text("ref", 64),
                sha: text("sha", 40),
                error: text("error", 1000),
                updated_at: Some(Utc::now()),
                from_commit: runner.update_status.take().and_then(|s| s.from_commit),
            });
            true
        };
        edit(&*self.hub.runners, runner_id, change).await?;
        tracing::info!(runner_id, state = name(state), "runner update status");
        Ok(())
    }

    /// Make `release` the default, unless somebody chose another than `seen`
    /// since; `None` then.
    pub(super) async fn replace_default(
        &self,
        seen: Option<&ProxyRef>,
        release: &ProxyRef,
    ) -> Result<Option<BTreeMap<String, String>>> {
        let (seen, new) = (json!(seen), || RunnerSetting { id: DEFAULT_PROXY.into(), value: Value::Null });
        let mut same = false;
        edit_or_insert(&*self.settings, DEFAULT_PROXY, new, |stored| {
            let current = serde_json::from_value::<ProxyRef>(stored.value.clone()).ok();
            same = json!(current) == seen;
            if same {
                stored.value = json!(release);
            }
            same
        })
        .await?;
        if !same {
            return Ok(None);
        }
        self.ask_all(self.followers().await?).await.map(Some)
    }

    /// The machines that run the default release.
    async fn followers(&self) -> Result<Vec<String>> {
        let follows = |r: &Runner| r.desired_proxy.is_none() && r.proxy_auto_update;
        Ok(self.hub.runners.list().await?.into_iter().filter(follows).map(|r| r.id).collect())
    }

    async fn ask_all(&self, runner_ids: Vec<String>) -> Result<BTreeMap<String, String>> {
        let mut asked = BTreeMap::new();
        for id in runner_ids {
            // One machine must not stop the others.
            let outcome = self.ask(&id, true).await.unwrap_or_else(|e| format!("error: {e}"));
            asked.insert(id, outcome);
        }
        Ok(asked)
    }

    /// Set, or with `None` clear, the release of some machines, or the default
    /// without `runner_ids`. Connected machines it concerns are asked at once;
    /// what came of it by machine.
    pub async fn set_target(
        &self,
        release: Option<&ProxyRef>,
        runner_ids: Option<&[String]>,
    ) -> Result<BTreeMap<String, String>> {
        let concerned = match runner_ids {
            None => {
                self.set_setting(DEFAULT_PROXY, json!(release)).await?;
                self.followers().await?
            }
            Some(ids) => {
                for id in ids {
                    let change = |runner: &mut Runner| {
                        runner.desired_proxy = release.cloned();
                        true
                    };
                    edit(&*self.hub.runners, id, change).await?;
                }
                ids.to_vec()
            }
        };
        self.ask_all(concerned).await
    }
}

fn name(state: UpdateState) -> String {
    json!(state).as_str().unwrap_or_default().to_owned()
}

//! Removes a finished run's directories on connected machines, and names the
//! ones that unfinished runs still need.
//!
//! Removal is best effort: a machine that is offline, runs an older proxy or
//! did not allow it keeps the directory until its own clean-up. That clean-up
//! goes by the last use, and a run can wait for a person for weeks without
//! one, so each machine hears regularly which directories must stay.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{Run, RunStatus};
use carrier_core::ports::{RunFilter, RunStore};
use carrier_core::{json, Value};

use super::hub::{CallError, Session};
use super::RunnerHub;

/// Where runs of older versions recorded their directories.
const STATE_PREFIX: &str = carrier_core::live::RUNNER_WORKSPACE;
const IN_USE_TRIES: u32 = 5;
const IN_USE_DELAY: Duration = Duration::from_secs(1);
/// acp-web-proxy's default clean-up stops a day after the last list.
const KEEP_EVERY: Duration = Duration::from_secs(60 * 60);

/// See the module documentation.
#[derive(Clone)]
pub struct RunnerWorkspaces {
    hub: Arc<RunnerHub>,
    runs: Arc<dyn RunStore>,
    others: Option<Arc<dyn KeptDirectories>>,
}

/// Names directories that must stay although no run has them.
#[async_trait]
pub trait KeptDirectories: Send + Sync {
    /// Those on the machine. Fails rather than leave one out.
    async fn on(&self, runner_id: &str) -> carrier_core::Result<Vec<String>>;
}

struct Recorded {
    runner_id: String,
    dir: String,
    state_key: Option<String>,
}

/// Every directory of `run`, each once.
fn recorded(run: &Run) -> Vec<Recorded> {
    let current = run.runner_workspaces.iter().map(|w| (w.runner_id.clone(), w.dir.clone(), None));
    let old = run.state.iter().filter(|(key, _)| key.starts_with(STATE_PREFIX)).filter_map(|(key, value)| {
        let text = |field: &str| value[field].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        Some((text("runner_id")?, text("dir")?, Some(key.clone())))
    });
    let mut found: Vec<Recorded> = Vec::new();
    for (runner_id, dir, state_key) in current.chain(old) {
        if !found.iter().any(|r| r.runner_id == runner_id && r.dir == dir) {
            found.push(Recorded { runner_id, dir, state_key });
        }
    }
    found
}

/// The machine checks this too. A path that names its own parent is never the
/// directory of a run.
fn is_safe(dir: &str) -> bool {
    let parts: Vec<&str> = dir.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    !parts.contains(&"..") && parts.last().is_some_and(|last| *last != ".")
}

impl RunnerWorkspaces {
    pub fn new(hub: Arc<RunnerHub>, runs: Arc<dyn RunStore>) -> Self {
        Self { hub, runs, others: None }
    }

    #[must_use]
    pub fn with(self, others: Arc<dyn KeptDirectories>) -> Self {
        Self { others: Some(others), ..self }
    }

    /// How many directories of `run` are gone. `forget`: take them off the run
    /// document, which must still exist.
    pub async fn remove(&self, run: &Run, forget: bool) -> usize {
        let mut gone = Vec::new();
        for place in recorded(run) {
            let (run_id, runner_id, dir) = (&run.id, &place.runner_id, &place.dir);
            if !is_safe(dir) {
                tracing::warn!(run_id, runner_id, dir, "unsafe workspace directory not removed");
                continue;
            }
            match self.ask_to_remove(runner_id, dir).await {
                Ok(answer) if answer["removed"] == true || answer["reason"] == "absent" => gone.push(place),
                Ok(answer) => tracing::info!(run_id, runner_id, dir, reason = %answer["reason"], "workspace kept"),
                Err(error) => tracing::info!(run_id, runner_id, dir, %error, "workspace kept"),
            }
        }
        if forget && !gone.is_empty() {
            if let Err(error) = self.forget(&run.id, &gone).await {
                tracing::warn!(run = run.id, %error, "removed workspaces stay recorded");
            }
        }
        gone.len()
    }

    /// Tell the machine now and every hour which directories must stay, until
    /// the session ends.
    pub(super) async fn keep_waiting(&self, session: &Session) {
        let runner_id = &session.runner_id;
        loop {
            match self.needed(runner_id).await {
                Ok(dirs) => match session.request("_proxy/keep_workspaces", json!({ "dirs": dirs })).await {
                    Ok(answer) => tracing::debug!(runner_id, kept = %answer["kept"], "named the workspaces to keep"),
                    Err(CallError::Refused(why)) if why.contains("unknown method") => {
                        tracing::info!(runner_id, "the acp-web-proxy is too old to be told which workspaces to keep");
                        return;
                    }
                    Err(error) => tracing::warn!(runner_id, %error, "could not name the workspaces to keep"),
                },
                // A list with gaps would give up what is missing in it.
                Err(error) => tracing::warn!(runner_id, %error, "could not read which workspaces to keep"),
            }
            tokio::time::sleep(KEEP_EVERY).await;
        }
    }

    /// Every directory on the machine that an unfinished run has, and the
    /// others that must stay.
    async fn needed(&self, runner_id: &str) -> carrier_core::Result<BTreeSet<String>> {
        let unfinished =
            RunFilter { statuses: RunStatus::INCOMPLETE.to_vec(), include_jobs: true, ..RunFilter::default() };
        let mut dirs = BTreeSet::new();
        for summary in self.runs.list(&unfinished).await?.0 {
            // The list leaves out the state, where older versions recorded them.
            let Some(run) = self.runs.get(&summary.id).await? else { continue };
            dirs.extend(recorded(&run).into_iter().filter(|r| r.runner_id == runner_id).map(|r| r.dir));
        }
        if let Some(others) = &self.others {
            dirs.extend(others.on(runner_id).await?);
        }
        Ok(dirs)
    }

    /// The run's last agent may still be shutting down in the directory.
    async fn ask_to_remove(&self, runner_id: &str, dir: &str) -> Result<Value, CallError> {
        let mut tries = 1;
        loop {
            let answer = self.hub.call(runner_id, "_proxy/remove_workspace", json!({ "dir": dir })).await?;
            if answer["reason"] != "in use" || tries == IN_USE_TRIES {
                return Ok(answer);
            }
            tries += 1;
            tokio::time::sleep(IN_USE_DELAY).await;
        }
    }

    async fn forget(&self, run_id: &str, gone: &[Recorded]) -> carrier_core::Result<()> {
        let dirs: Vec<(String, String)> = gone.iter().map(|r| (r.runner_id.clone(), r.dir.clone())).collect();
        self.runs.remove_workspaces(run_id, &dirs).await?;
        let keys: Vec<String> = gone.iter().filter_map(|r| r.state_key.clone()).collect();
        if keys.is_empty() {
            Ok(())
        } else {
            self.runs.unset_state(run_id, &keys).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_that_are_not_a_runs() {
        for (dir, safe) in [
            ("/work/run-1", true),
            ("C:\\work\\run-1", true),
            ("/work/../etc", false),
            ("/work/..", false),
            ("/work/.", false),
            ("C:\\work\\..\\x", false),
            ("/", false),
            ("", false),
        ] {
            assert_eq!(is_safe(dir), safe, "{dir}");
        }
    }

    #[test]
    fn both_forms_are_read_once() {
        let mut run: Run = Run::new("r", "w", "");
        run.runner_workspaces.push(carrier_core::model::RunnerWorkspace {
            step_id: "a".into(),
            runner_id: "m".into(),
            dir: "/w/r".into(),
            recorded_at: chrono::Utc::now(),
        });
        run.state = json!({
            "_runner_workspace_a": {"runner_id": "m", "dir": "/w/r"},
            "_runner_workspace_b": {"runner_id": "n", "dir": "/x/r"},
            "_runner_workspace_c": {"runner_id": "n"},
        })
        .as_object()
        .unwrap()
        .clone();
        let found: Vec<_> = recorded(&run).into_iter().map(|r| (r.runner_id, r.dir, r.state_key)).collect();
        assert_eq!(
            found,
            [("m".into(), "/w/r".into(), None), ("n".into(), "/x/r".into(), Some("_runner_workspace_b".into())),]
        );
    }

    struct Chats(Option<&'static str>);

    #[async_trait]
    impl KeptDirectories for Chats {
        async fn on(&self, runner_id: &str) -> carrier_core::Result<Vec<String>> {
            let dir = self.0.ok_or_else(|| carrier_core::Error::Unavailable("no database".into()))?;
            Ok(vec![format!("{dir}-{runner_id}")])
        }
    }

    #[tokio::test]
    async fn a_list_without_the_others_is_not_sent() {
        let bench = crate::testing::Bench::new().await;
        let workspaces = RunnerWorkspaces::new(bench.hub.clone(), bench.desk.runs.clone());
        let kept = workspaces.clone().with(Arc::new(Chats(Some("/w/chat"))));
        assert_eq!(kept.needed("m").await.unwrap(), BTreeSet::from(["/w/chat-m".to_owned()]));
        assert!(workspaces.with(Arc::new(Chats(None))).needed("m").await.is_err());
    }
}

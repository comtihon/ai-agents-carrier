//! Calls about GitHub Actions.

use carrier_core::{json, Error, Value};
use reqwest::Method;

use crate::github::api::{Installation, Repo};
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

/// The App whose check runs are jobs of GitHub Actions.
pub(in crate::github) const APP: &str = "github-actions";
const JOBS: usize = 100;

impl Installation {
    /// A job. It has the id of its check run.
    pub(in crate::github) async fn job(&self, repo: &Repo, job: u64) -> ApiResult<Value> {
        self.get(&format!("/repos/{}/actions/jobs/{job}", repo.as_str()), "reading the job").await
    }

    /// The workflow run a job belongs to.
    pub(super) async fn run_of_job(&self, repo: &Repo, job: u64) -> ApiResult<u64> {
        let run = self.job(repo, job).await?["run_id"].as_u64();
        run.ok_or_else(|| Error::Upstream("GitHub's answer names no workflow run".into()).into())
    }

    /// The file and the name of the workflow a run belongs to.
    pub(super) async fn workflow_of_run(&self, repo: &Repo, run: u64) -> ApiResult<(String, String)> {
        let path = format!("/repos/{}/actions/runs/{run}", repo.as_str());
        let run = self.get(&path, "reading the workflow run").await?;
        let file = text(&run["path"]);
        Ok((file.split('@').next().unwrap_or_default().to_owned(), text(&run["name"])))
    }

    /// The jobs of a run's last attempt; `None` when there are more than
    /// GitHub lists at once.
    pub(super) async fn jobs(&self, repo: &Repo, run: u64) -> ApiResult<Option<Vec<Value>>> {
        let path = format!("/repos/{}/actions/runs/{run}/jobs?filter=latest&per_page={JOBS}", repo.as_str());
        let answer = self.get(&path, "listing the jobs").await?;
        let jobs = items(&answer["jobs"]).to_vec();
        Ok((jobs.len() < JOBS).then_some(jobs))
    }

    /// Run all jobs again, or only those that failed.
    pub(super) async fn rerun(&self, repo: &Repo, run: u64, only_failed: bool) -> ApiResult<()> {
        let what = if only_failed { "rerun-failed-jobs" } else { "rerun" };
        let path = format!("/repos/{}/actions/runs/{run}/{what}", repo.as_str());
        self.call(Method::POST, &path, "running the checks again", Some(json!({}))).await.map(drop)
    }
}

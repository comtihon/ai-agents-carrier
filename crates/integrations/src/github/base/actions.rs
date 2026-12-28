//! Calls about GitHub Actions, and closing a pull request.

use carrier_core::{json, Error, Value};
use reqwest::Method;

use crate::github::api::{encoded, Installation, Repo};
use crate::shared::http::ApiResult;
use crate::shared::json::items;

/// The App whose check runs are jobs of GitHub Actions.
pub(super) const APP: &str = "github-actions";
const JOBS: usize = 100;

impl Installation {
    /// The workflow run a job belongs to. A job has the id of its check run.
    pub(super) async fn run_of_job(&self, repo: &Repo, job: u64) -> ApiResult<u64> {
        let path = format!("/repos/{}/actions/jobs/{job}", repo.as_str());
        let run = self.get(&path, "reading the job").await?["run_id"].as_u64();
        run.ok_or_else(|| Error::Upstream("GitHub's answer names no workflow run".into()).into())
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

    pub(super) async fn close_pull(&self, repo: &Repo, number: u64) -> ApiResult<()> {
        let path = format!("/repos/{}/pulls/{number}", repo.as_str());
        self.call(Method::PATCH, &path, "closing the pull request", Some(json!({"state": "closed"}))).await.map(drop)
    }

    /// The id of a commit's files; equal for commits with the same ones.
    pub(super) async fn files_id(&self, repo: &Repo, commit: &str) -> ApiResult<String> {
        let path = format!("/repos/{}/git/commits/{}", repo.as_str(), encoded(commit));
        let id = self.get(&path, "reading the commit").await?["tree"]["sha"].as_str().map(str::to_owned);
        id.ok_or_else(|| Error::Upstream("GitHub's answer names no files".into()).into())
    }
}

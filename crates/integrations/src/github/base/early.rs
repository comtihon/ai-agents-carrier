//! `retry_checks`: checks that failed before a step of the project ran, because
//! of the runner or GitHub. Neither a commit nor a repair of the base branch
//! helps, but time may: the jobs run again, a few times, and then a person is
//! told what is wrong with them.

use std::collections::BTreeSet;
use std::time::Duration;

use carrier_core::Value;
use chrono::{DateTime, Utc};

use super::actions::APP;
use super::health::{Look, Patient, Standing, Status, LAG};
use super::notes::key;
use super::tip::is_within;
use crate::github::apps::Needs;
use crate::github::readiness::{Check, Verdict};
use crate::shared::http::ApiResult;
use crate::shared::json::{cut, items, text};

/// How long after a failure the jobs run again, once for each of these: whoever
/// repairs a runner needs some time.
const PAUSES: [Duration; 3] = [Duration::from_secs(2 * 60), Duration::from_secs(10 * 60), Duration::from_secs(30 * 60)];
/// Of a pull request that changes what these steps do: it may be the cause.
const SUSPECT: usize = 1;
/// Files GitHub lists at once.
const MAX_FILES: usize = 100;
/// Steps that GitHub adds in front of those of a workflow.
const BUILT_IN: [&str; 2] = ["Set up job", "Initialize containers"];
const CHECKOUT: &str = "Run actions/checkout@";
/// What people call that step, in lower case and without spaces.
const CHECKOUT_NAMES: [&str; 5] = ["checkout", "checkoutcode", "checkoutrepo", "checkoutrepository", "checkoutsources"];

/// A job that no step of the project had a part in.
struct Early {
    run: u64,
    /// Where it failed; names in it are a stranger's.
    place: String,
}

/// Where a job failed, if that was before a step of the project could fail. In
/// doubt it was not.
fn early_place(job: &Value) -> Option<String> {
    if job["conclusion"] != "failure" {
        return None;
    }
    let has_failed = |step: &&Value| step["conclusion"] == "failure" || step["conclusion"] == "timed_out";
    let Some(step) = items(&job["steps"]).iter().find(has_failed) else {
        return Some("no step failed, so its runner never started it or was lost".into());
    };
    let name = text(&step["name"]);
    let plain: String = name.to_lowercase().split_whitespace().collect();
    let is_early =
        BUILT_IN.contains(&name.as_str()) || name.starts_with(CHECKOUT) || CHECKOUT_NAMES.contains(&plain.as_str());
    is_early.then(|| format!("it failed in the step {}", quoted(&name)))
}

/// A name in a comment: no mention, and nothing that ends the quote.
fn quoted(name: &str) -> String {
    format!("`{}`", cut(&name.replace(['`', '\n', '\r'], " "), 100))
}

/// Whether `path` decides how a job is set up or what a checkout does.
fn is_about_setup(path: &str) -> bool {
    path.starts_with(".github/") || [".gitattributes", ".gitmodules"].iter().any(|name| path.ends_with(name))
}

impl Patient<'_> {
    /// Run the checks again that failed early. `installation` and `rule` are
    /// what the run was started for.
    pub async fn retry_early(&self, installation: &str, rule: &str) -> ApiResult<Look> {
        let case = match self.read().await? {
            Ok(case) => case,
            Err(over) => return Ok(Look::Over(over)),
        };
        let done = |status, reason: Option<String>| Ok(Look::Done(case.health(status, reason)));
        // The time of this step is over, not the number of attempts.
        let wait = || Ok(Look::Wait(case.health(Status::Rerun, None)));
        let notes = self.notes();
        // Another run, which somebody or a base branch that works asked for, counts anew. So does
        // this one after a yes: whoever gave it has seen to the runner.
        let mut of = format!("{}:{}:{}", self.number, self.run_id, case.head);
        if self.approvals > 0 {
            of += &format!(":{}", self.approvals);
        }
        let asked_key = key("early", self.repo, &of);
        let mut asked: Vec<DateTime<Utc>> = notes.read(&asked_key).await?.unwrap_or_default();
        let is_running = case.checks.iter().any(|check| check.verdict == Verdict::Pending);
        let red: Vec<&Check> = case.red().collect();
        if red.is_empty() {
            return match (asked.is_empty(), is_running) {
                (true, _) => done(Status::Own, None),
                (false, true) => wait(),
                (false, false) => {
                    notes.forget(&asked_key).await?;
                    done(Status::Rerun, None)
                }
            };
        }
        if is_running {
            return wait();
        }
        let Some(early) = self.early(&red).await? else { return done(Status::Own, None) };
        if self.standing(&case).await? == Standing::Outdated && self.may_sync(&case).await? {
            return done(Status::Outdated, Some(format!("the pull request lacks commits of {}", case.base)));
        }

        let is_suspect = self.changes_setup().await?;
        let pauses = if is_suspect { &PAUSES[..SUSPECT] } else { &PAUSES[..] };
        let places: Vec<String> =
            early.iter().map(|(name, early)| format!("{}: {}", quoted(name), early.place)).collect();
        let give_up = async |why: String| {
            if is_suspect {
                return done(Status::Own, Some(why));
            }
            let mut reason = format!("{}. {why}.", places.join("; "));
            // As with a repair: nothing waits for the base branch of these two.
            if !case.is_base_fix() && !case.is_fork_update(self.repo) {
                notes.save_wait(&self.wait_for(&case, installation, rule, true)).await?;
                reason += &format!(" This pull request continues by itself once {} passes these checks.", case.base);
            }
            done(Status::Infrastructure, Some(reason))
        };
        let last = asked.last().copied();
        let is_old = |check: &&Check| check.completed_at.is_none_or(|at| last.is_some_and(|last| at < last));
        if last.is_some_and(|last| is_within(last, LAG)) && red.iter().any(is_old) {
            return wait();
        }
        let Some(pause) = pauses.get(asked.len()) else {
            return give_up(format!("carrier ran them again {} times", asked.len())).await;
        };
        let since = red.iter().filter_map(|check| check.completed_at).chain(last).max();
        if since.is_some_and(|since| is_within(since, *pause)) {
            return wait();
        }
        let writer = match self.github.writer(None, self.client, self.repo, &Needs::ACTIONS).await? {
            Ok(writer) => writer,
            Err(why) => return give_up(format!("carrier cannot run them again: {why}")).await,
        };
        // Written first: a request whose answer gets lost counts, too.
        asked.push(Utc::now());
        notes.write(&asked_key, &asked).await?;
        for run in early.iter().map(|(_, early)| early.run).collect::<BTreeSet<u64>>() {
            match writer.rerun(self.repo, run, true).await {
                Err(error) if !error.error.is_transient() => {
                    return give_up(format!("carrier cannot run them again: {error}")).await;
                }
                Err(error) => tracing::warn!(repo = self.repo.as_str(), run, %error, "GitHub: not run again"),
                Ok(()) => tracing::info!(repo = self.repo.as_str(), run, "GitHub: running early failures again"),
            }
        }
        wait()
    }

    /// Name and failure of each red check; `None` when one of them may have
    /// failed because of the project.
    async fn early(&self, red: &[&Check]) -> ApiResult<Option<Vec<(String, Early)>>> {
        let mut found = Vec::new();
        // Jobs of a matrix are cancelled because another one failed.
        for check in red.iter().filter(|check| check.conclusion != "cancelled") {
            if check.app != APP {
                return Ok(None);
            }
            let job = match self.client.job(self.repo, check.id).await {
                Ok(job) => job,
                Err(error) if error.error.is_transient() => return Err(error),
                // No job, or carrier may not read it.
                Err(_) => return Ok(None),
            };
            let Some((place, run)) = early_place(&job).zip(job["run_id"].as_u64()) else { return Ok(None) };
            found.push((check.name.clone(), Early { run, place }));
        }
        Ok((!found.is_empty()).then_some(found))
    }

    async fn changes_setup(&self) -> ApiResult<bool> {
        let path = format!("/repos/{}/pulls/{}/files?per_page={MAX_FILES}", self.repo.as_str(), self.number);
        let answer = self.client.get(&path, "listing the files of the pull request").await?;
        let files = items(&answer);
        let is_it = |file: &Value| is_about_setup(&text(&file["filename"]));
        Ok(files.len() >= MAX_FILES || files.iter().any(is_it))
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn place(conclusion: &str, steps: &[(&str, &str)]) -> Option<String> {
        let steps: Vec<Value> = steps.iter().map(|(name, end)| json!({"name": name, "conclusion": end})).collect();
        early_place(&json!({"conclusion": conclusion, "steps": steps}))
    }

    #[test]
    fn only_what_fails_before_the_project_is_early() {
        for step in ["Set up job", "Run actions/checkout@v4", "Checkout", "Check out code", "Initialize containers"] {
            // A step with `if: always()` runs all the same.
            let steps = [(step, "failure"), ("Test", "skipped"), ("Disk left", "success"), ("Upload", "failure")];
            assert!(place("failure", &steps).unwrap().contains(step), "{step}");
        }
        assert!(place("failure", &[]).unwrap().contains("runner"));
        assert!(place("failure", &[("Set up job", "success")]).unwrap().contains("runner"));
        for step in ["Test", "Run make checkout", "Checkout tests", "Run actions/checkout-tests", "Run checkout"] {
            let steps = [("Set up job", "success"), ("Run actions/checkout@v4", "success"), (step, "failure")];
            assert_eq!(place("failure", &steps), None, "{step}");
        }
        assert_eq!(place("cancelled", &[]), None);
        assert_eq!(place("timed_out", &[]), None);
    }

    #[test]
    fn a_name_cannot_leave_its_quote() {
        assert_eq!(quoted("a`\n@ada"), "`a  @ada`");
    }
}

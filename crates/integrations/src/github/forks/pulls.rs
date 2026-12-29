//! The pull request that brings a fork up to date.
//!
//! What is to be done is decided before anything is written: an approval is
//! about one commit, and nothing may join it unseen.

use carrier_core::{json, Error, Value};

use super::runs::{work_on, Earlier, MAX_RUNS, REMEMBER};
use super::update::{Lagging, Look, State, Task, Updater, Working};
use super::BRANCH;
use crate::github::api::{encoded, Installation, NewPull, Repo};
use crate::github::approval::{record, recorded, Validated, LABEL as APPROVED};
use crate::github::apps::Needs;
use crate::github::events::label_names;
use crate::github::pull_guard::is_by;
use crate::github::readiness::failing;
use crate::github::router::head_key;
use crate::github::sync::Commits;
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

const NEEDS_PERSON: &str = "carrier-needs-human";

/// The workflow that merges may want more than the label.
const NO_RECORD: &str = "an earlier version of the workflow approved it without naming the commit; if nothing merges \
                         it, merge it by hand";

fn number_of(pr: &Value) -> ApiResult<u64> {
    let number = pr["number"].as_u64();
    number.ok_or_else(|| Error::Upstream("GitHub gave no pull request".into()).into())
}

fn head_of(pr: &Value) -> String {
    text(&pr["head"]["sha"])
}

fn has(pr: &Value, label: &str) -> bool {
    label_names(pr).iter().any(|name| name == label)
}

/// Names a pull request in claims and in the keys of its runs.
fn pull_key(repo: &Repo, number: u64) -> String {
    head_key(repo.as_str(), number, "")
}

/// Held for a commit that carrier approved.
fn approved_key(repo: &Repo, number: u64, head: &str) -> String {
    format!("fork-approved:{}", head_key(repo.as_str(), number, head))
}

/// Held for work a run ended without an update.
fn decided_key(work: &str) -> String {
    format!("fork-decided:{work}")
}

impl Updater<'_> {
    pub async fn through_pull_request(&self, lagging: &Lagging) -> ApiResult<Look> {
        let Lagging { client, fork, tip, .. } = lagging;
        let repo = &fork.repo;
        let bot = self.router.github.own_bot().await?;
        let is_ours = |pr: &&Value| {
            text(&pr["head"]["ref"]).starts_with(BRANCH)
                && text(&pr["head"]["repo"]["full_name"]).eq_ignore_ascii_case(repo.as_str())
                && text(&pr["base"]["ref"]) == fork.target
                && is_by(pr, &bot)
        };
        let open = client.open_pulls(repo).await?;
        let mut ours: Vec<u64> = open.iter().filter(is_ours).filter_map(|pr| pr["number"].as_u64()).collect();
        ours.sort_unstable();
        let Some(number) = ours.pop() else { return self.open(lagging, None).await };
        self.close_replaced(lagging, &ours, number).await?;
        let pr = client.pull(repo, number).await?;
        let pull = pull_key(repo, number);
        if let Some(run) = self.router.runs.find_active_by_dedup_prefix(self.workflow_id, &pull).await? {
            // Its next pass, or the next night, brings the rest.
            return self.working(lagging, &pr, run.id);
        }
        let compared = client.compare(repo, &tip.sha, &head_of(&pr)).await?;
        if compared.behind == 0 {
            return self.go_on(lagging, &pr, None).await;
        }
        let commits = Commits { base: compared.merge_base, ours: head_of(&pr), theirs: tip.sha.clone() };
        self.renew(lagging, &pr, &commits).await
    }

    fn working(&self, lagging: &Lagging, pr: &Value, run_id: String) -> ApiResult<Look> {
        let Lagging { fork, tip, .. } = lagging;
        let task = Task::Update { number: number_of(pr)?, target: fork.target.clone(), upstream: tip.sha.clone() };
        let repo = fork.repo.as_str().to_owned();
        Ok(Look::Working(Working { run_id, repo, task }))
    }

    /// The pull request has everything upstream has: work on it, unless that
    /// was done. `slot` is the claim of a run that was taken already.
    async fn go_on(&self, lagging: &Lagging, pr: &Value, slot: Option<String>) -> ApiResult<Look> {
        if !lagging.has_changes && head_of(pr) == lagging.tip.sha {
            return self.approve(lagging, pr).await;
        }
        let Lagging { client, fork, commits, .. } = lagging;
        let (repo, number, head) = (&fork.repo, number_of(pr)?, head_of(pr));
        let claims = &self.router.github.claims;
        let done = |state, why: Option<&str>| Ok(lagging.done_on(pr, state, why.map(str::to_owned)));
        let work = work_on(lagging, pr);
        if claims.is_held(&decided_key(&work)).await? {
            return if !claims.is_held(&approved_key(repo, number, &head)).await? {
                done(State::NeedsPerson, Some("nothing changed since the last run; see the pull request"))
            } else if has(pr, APPROVED) {
                self.tell_who_merges(client, repo, pr).await?;
                let bot = self.router.github.own_bot().await?;
                let is_recorded = recorded(client, repo, number, &bot).await?.is_some();
                done(State::Ready, (!is_recorded).then_some(NO_RECORD))
            } else {
                done(State::NeedsPerson, Some("somebody took the approval back; merge or close the pull request"))
            };
        }
        let key = match self.earlier(self.workflow_id, &work).await? {
            Earlier::Free(key) => key,
            Earlier::Active(run) => return self.working(lagging, pr, run.id),
            Earlier::Decided(_) | Earlier::GivenUp => {
                let why = "the last run ended without an update, and nothing changed since; see the pull request";
                return done(State::NeedsPerson, Some(why));
            }
        };
        let slot = match slot {
            Some(slot) => slot,
            None => match self.take_slot(&pull_key(repo, number)).await? {
                Some(slot) => slot,
                None => return done(State::NeedsPerson, Some(&out_of_runs())),
            },
        };
        let start = async {
            // It is about another commit, or another state of the target.
            self.take_approval_back(client, repo, pr).await?;
            self.start_update(lagging, pr, key).await
        };
        let run_id = self.using_slot(&slot, start.await).await?;
        tracing::info!(repo = repo.as_str(), number, onto = commits.ours, run_id, "GitHub: working on a fork");
        if has(pr, NEEDS_PERSON) {
            // It gets the label again if that run does not solve it either.
            client.remove_label(repo, number, NEEDS_PERSON).await?;
        }
        self.working(lagging, pr, run_id)
    }

    /// Bring the open pull request what is new upstream; `commits` are about
    /// its branch.
    async fn renew(&self, lagging: &Lagging, pr: &Value, commits: &Commits) -> ApiResult<Look> {
        let Lagging { client, fork, tip, .. } = lagging;
        let (repo, number, branch) = (&fork.repo, number_of(pr)?, text(&pr["head"]["ref"]));
        let news = match self.news(lagging, commits).await? {
            Ok(news) => news,
            Err(look) => return Ok(look),
        };
        let mut slot = None;
        if lagging.has_changes || !news.is_whole() {
            self.check_start().await?;
            slot = self.take_slot(&pull_key(repo, number)).await?;
            if slot.is_none() {
                return Ok(lagging.done_on(pr, State::NeedsPerson, Some(out_of_runs())));
            }
        }
        let write = async {
            self.take_approval_back(client, repo, pr).await?;
            let message = format!("Merge {} of {} into {branch}", tip.name, tip.repo);
            let brought = news.bring((client, &self.writers(&fork.target, &branch)), repo, &branch, &message).await?;
            if let Ok(head) = &brought {
                let (title, body) = self.describe(lagging, head).await?;
                let change = json!({"title": title, "body": body});
                self.opener(client, repo).await?.edit_pull(repo, number, change).await?;
            }
            ApiResult::Ok(brought)
        };
        let written = write.await;
        let written = match &slot {
            Some(slot) => self.using_slot(slot, written).await?,
            None => written?,
        };
        if let Err(why) = written {
            tracing::info!(repo = repo.as_str(), number, why, "GitHub: an update of a fork is replaced");
            if let Some(slot) = &slot {
                self.router.github.claims.release(slot).await?;
            }
            return self.open(lagging, Some(pr)).await;
        }
        self.go_on(lagging, &client.pull(repo, number).await?, slot).await
    }

    /// Open a pull request with everything upstream has, instead of `old` if
    /// upstream's changes conflict with what was merged there.
    async fn open(&self, lagging: &Lagging, old: Option<&Value>) -> ApiResult<Look> {
        let Lagging { client, fork, tip, commits, .. } = lagging;
        let repo = &fork.repo;
        let branch = format!("{BRANCH}{}", tip.sha.chars().take(12).collect::<String>());
        if let Some(closed) = client.unmerged_pull(repo, &branch, &self.router.github.own_bot().await?).await? {
            let why = "somebody closed the pull request; the next change of upstream opens a new one";
            return Ok(lagging.done_on(&closed, State::Declined, Some(why.to_owned())));
        }
        let news = match self.news(lagging, commits).await? {
            Ok(news) => news,
            Err(look) => return Ok(look),
        };
        if lagging.has_changes || !news.is_whole() {
            self.check_start().await?;
        }
        self.remove_merged(lagging, &branch).await?;
        let head = news.create((client, &self.writers(&fork.target, &branch)), repo, &branch).await?;
        let (title, mut body) = self.describe(lagging, &head).await?;
        if let Some(old) = old {
            body += &format!(
                "\n\nThis replaces #{}: upstream has changes that conflict with what was merged there.",
                number_of(old)?
            );
        }
        let pull = NewPull { title, head: branch, base: fork.target.clone(), body, draft: false };
        let pr = self.opener(client, repo).await?.create_pull(repo, &pull).await?;
        if let Some(old) = old {
            let (old, new) = (number_of(old)?, number_of(&pr)?);
            self.close_replaced(lagging, &[old], new).await?;
        }
        self.go_on(lagging, &pr, None).await
    }

    async fn opener(&self, client: &Installation, repo: &Repo) -> ApiResult<Installation> {
        let opener = self.router.github.writer(None, client, repo, &Needs::OPEN).await?;
        Ok(opener.map_err(Error::from)?)
    }

    /// Close pull requests that `new` replaces. Their branches stay: somebody
    /// may have worked on them.
    async fn close_replaced(&self, lagging: &Lagging, old: &[u64], new: u64) -> ApiResult<()> {
        let Lagging { client, fork, .. } = lagging;
        for number in old {
            self.inherit_slots(&pull_key(&fork.repo, *number), &pull_key(&fork.repo, new)).await?;
            let why = format!(
                "Upstream has changes that conflict with what was merged here. carrier starts again in #{new}; the \
                 commits of this branch stay on it."
            );
            client.comment(&fork.repo, *number, &why).await?;
            self.opener(client, &fork.repo).await?.edit_pull(&fork.repo, *number, json!({"state": "closed"})).await?;
        }
        Ok(())
    }

    async fn take_approval_back(&self, client: &Installation, repo: &Repo, pr: &Value) -> ApiResult<()> {
        if has(pr, APPROVED) {
            client.remove_label(repo, number_of(pr)?, APPROVED).await?;
        }
        Ok(())
    }

    /// Nothing of the fork can be lost or broken by upstream's own commit, so
    /// nobody has to look at it.
    async fn approve(&self, lagging: &Lagging, pr: &Value) -> ApiResult<Look> {
        let Lagging { client, fork, .. } = lagging;
        let (repo, number, head) = (&fork.repo, number_of(pr)?, head_of(pr));
        let claims = &self.router.github.claims;
        let person = |why: &str| Ok(lagging.done_on(pr, State::NeedsPerson, Some(why.to_owned())));
        let approved = approved_key(repo, number, &head);
        let base = text(&pr["base"]["ref"]);
        let (validated, bot) = (Validated { head: &head, base: &base }, self.router.github.own_bot().await?);
        if !claims.is_held(&approved).await? {
            // Only a label that is added starts the merge workflow.
            self.take_approval_back(client, repo, pr).await?;
            claims.claim(&approved, REMEMBER).await?;
            let write = async {
                record(client, repo, number, validated, &bot).await?;
                client.add_labels(repo, number, &[APPROVED.to_owned()]).await
            };
            self.using_slot(&approved, write.await).await?;
        } else if !has(pr, APPROVED) {
            return person("somebody took the approval back; merge or close the pull request");
        } else {
            // An earlier version of carrier approved without one.
            record(client, repo, number, validated, &bot).await?;
        }
        self.tell_who_merges(client, repo, pr).await?;
        Ok(lagging.done_on(pr, State::Ready, None))
    }

    /// What a completed run came to: `pr` as it is now, for these commits of
    /// the target and of upstream.
    pub async fn verdict(
        &self,
        client: &Installation,
        repo: &Repo,
        (pr, target, upstream): (&Value, &str, &str),
    ) -> ApiResult<(State, Option<&'static str>)> {
        let (number, head) = (number_of(pr)?, head_of(pr));
        let claims = &self.router.github.claims;
        let is_approved = has(pr, APPROVED);
        if !is_approved && !has(pr, NEEDS_PERSON) {
            return Ok((
                State::Failed,
                Some("its run ended without a result; an older version of the workflow does not know updates of forks: reset it"),
            ));
        }
        if is_approved && client.compare(repo, target, &head).await?.behind > 0 {
            return Ok((State::Skipped, Some("the fork changed during the run; the next pass goes on")));
        }
        let (base, bot) = (text(&pr["base"]["ref"]), self.router.github.own_bot().await?);
        let last = if is_approved { recorded(client, repo, number, &bot).await? } else { None };
        if last.is_some_and(|record| !record.is_about(Validated { head: &head, base: &base })) {
            return Ok((State::Skipped, Some("somebody pushed during the run; the next pass goes on")));
        }
        let work = format!("{}:onto-{target}:at-{head}", head_key(repo.as_str(), number, upstream));
        claims.claim(&decided_key(&work), REMEMBER).await?;
        if !is_approved {
            return Ok((State::NeedsPerson, Some("the pull request says what is needed")));
        }
        claims.claim(&approved_key(repo, number, &head), REMEMBER).await?;
        self.tell_who_merges(client, repo, pr).await?;
        Ok((State::Ready, None))
    }

    /// The workflow that merges waits for green checks. Those that fail for
    /// reasons of the fork's own never get green, so say so, once.
    async fn tell_who_merges(&self, client: &Installation, repo: &Repo, pr: &Value) -> ApiResult<()> {
        let (number, head) = (number_of(pr)?, head_of(pr));
        let red = failing(client, repo, &head, &self.router.github.app_slug().await?).await?;
        let told = format!("fork-told:{}", head_key(repo.as_str(), number, &head));
        if red.is_empty() || !self.router.github.claims.claim(&told, REMEMBER).await? {
            return Ok(());
        }
        let names: Vec<String> = red.iter().map(|name| format!("`{}`", name.replace('`', ""))).collect();
        let why = format!(
            "This update is ready, but these checks fail: {}. A workflow that merges approved updates waits for its \
             checks to succeed. If they fail on {} as well, a person has to merge this pull request, with a merge \
             commit.",
            names.join(", "),
            text(&pr["base"]["ref"]),
        );
        let said = client.comment(repo, number, &why).await.map(drop);
        self.using_slot(&told, said).await
    }

    /// Delete the branches of earlier updates that the target has.
    async fn remove_merged(&self, lagging: &Lagging, new: &str) -> ApiResult<()> {
        let Lagging { client, fork, commits, .. } = lagging;
        let open = client.open_pulls(&fork.repo).await?;
        for (branch, sha) in client.branches_like(&fork.repo, BRANCH).await? {
            let is_used = branch == new || open.iter().any(|pr| pr["head"]["ref"] == branch.as_str());
            if !is_used && client.compare(&fork.repo, &sha, &commits.ours).await?.behind == 0 {
                client.delete_branch(&fork.repo, &branch).await?;
            }
        }
        Ok(())
    }
}

fn out_of_runs() -> String {
    format!("{MAX_RUNS} runs worked on the pull request already; merge or close it")
}

impl Installation {
    /// A closed pull request by `login` from `branch` that was not merged.
    async fn unmerged_pull(&self, repo: &Repo, branch: &str, login: &str) -> ApiResult<Option<Value>> {
        let owner = repo.as_str().split('/').next().unwrap_or_default();
        let path =
            format!("/repos/{}/pulls?state=closed&head={}", repo.as_str(), encoded(&format!("{owner}:{branch}")));
        let closed = self.get(&path, "listing closed pull requests").await?;
        let is_unmerged = |pr: &&Value| pr["head"]["ref"] == branch && pr["merged_at"].is_null() && is_by(pr, login);
        Ok(items(&closed).iter().find(is_unmerged).cloned())
    }
}

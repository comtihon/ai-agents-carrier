//! The files a repository needs: Dependabot's configuration and the workflows
//! that merge what carrier approved.

use carrier_core::{Error, Object, Result};
use carrier_workflow::packs::setups::{Need, NeedStatus, ProposedFile};

use super::files::{self, Merging, OldMerge, Snapshot, Waits, WORKFLOWS};
use super::needs::{need, Place, Plan, FORK_MERGE};
use super::GitHubSetups;
use crate::github::api::{Installation, Repo};
use crate::github::readiness::failing;
use crate::shared::json::text;

impl GitHubSetups {
    /// `branch` of `repo`, or its default branch; the inner error says why it is
    /// unknown.
    async fn snapshot(
        &self,
        main: &Installation,
        repo: &Repo,
        branch: Option<&str>,
    ) -> Result<Result<Snapshot, String>> {
        let view = main.get(&format!("/repos/{}", repo.as_str()), "reading the repository").await?;
        let branch = branch.map_or_else(|| text(&view["default_branch"]), str::to_owned);
        let commit = main.branch_sha(repo, &branch).await?;
        Ok(match main.tree(repo, &commit).await? {
            Some((tree, files)) => Ok(Snapshot { branch, commit, tree, files, private: view["private"] == true }),
            None => {
                Err("The repository has more files than GitHub lists, so carrier cannot tell what is there.".into())
            }
        })
    }

    /// The prerequisites that are files of `place`.
    pub(super) async fn files(&self, place: &Place<'_>, options: &Object) -> Vec<Need> {
        let Place { target, keys, .. } = place;
        let unknown = |why: &str| keys.iter().map(|key| unknown(key, why)).collect::<Vec<_>>();
        let looked = async {
            let repo = Repo::parse(target)?;
            let main = self.github.client_for("", target).await?;
            let plans = match self.plans(&main, &repo, place, options).await? {
                Ok(plans) => plans,
                Err(why) => return Ok(unknown(&why)),
            };
            let mut needs = Vec::new();
            for Plan { at, needs: found } in plans {
                let proposed = self.open_proposal(&main, &repo, &at.branch).await?;
                needs.extend(found.into_iter().map(|need| match &proposed {
                    Some(pr) if need.status == NeedStatus::Carrier => Need {
                        status: NeedStatus::User,
                        detail: "carrier opened a pull request with it: review and merge it.".into(),
                        link: Some(text(&pr["html_url"])),
                        ..need
                    },
                    _ => need,
                }));
            }
            Ok::<_, Error>(needs)
        };
        // One repository that cannot be read must not hide the others.
        let needs = looked.await.unwrap_or_else(|error| unknown(&error.to_string()));
        needs.into_iter().map(|need| Need { target: Some((*target).to_owned()), ..need }).collect()
    }

    /// What `place` needs, for each branch that needs something of its own; the
    /// inner error says why that is unknown.
    pub(super) async fn plans(
        &self,
        main: &Installation,
        repo: &Repo,
        place: &Place<'_>,
        options: &Object,
    ) -> Result<Result<Vec<Plan>, String>> {
        let at = match self.snapshot(main, repo, None).await? {
            Ok(at) => at,
            Err(why) => return Ok(Err(why)),
        };
        let mut needs = Vec::new();
        for key in &place.keys {
            needs.push(match (*key, place.merged_into) {
                ("dependabot", _) => dependabot(&at),
                (FORK_MERGE, Some(branch)) => {
                    self.merge_workflow(main, repo, &at, (FORK_MERGE, Merging::Fork(branch)), options).await?
                }
                (key, _) => {
                    let merging = Merging::Updates { base_fixes: files::merges_base_fixes(options) };
                    self.merge_workflow(main, repo, &at, (key, merging), options).await?
                }
            });
        }
        let other = place.merged_into.filter(|branch| *branch != at.branch);
        let mut plans = vec![Plan { at, needs }];
        if let Some(branch) = other {
            let at = match self.snapshot(main, repo, Some(branch)).await? {
                Ok(at) => at,
                Err(why) => return Ok(Err(why)),
            };
            if let Some(file) = files::approved_file(&at.files) {
                let why = format!(
                    "GitHub takes this file from {branch} for a pull request into it; without it only the schedule \
                     merges."
                );
                let need = self.proposable(main, repo, FORK_MERGE, vec![file], &why).await?;
                plans.push(Plan { at, needs: vec![need] });
            }
        }
        Ok(Ok(plans))
    }

    /// `files` are missing: carrier can propose them, or a person adds them.
    async fn proposable(
        &self,
        main: &Installation,
        repo: &Repo,
        key: &str,
        files: Vec<ProposedFile>,
        what: &str,
    ) -> Result<Need> {
        let (status, detail) = match self.workflows_writer(main, repo).await? {
            Ok(_) => (NeedStatus::Carrier, format!("carrier can propose the workflow files. {what}")),
            Err(why) => (NeedStatus::User, format!("Add these files by hand: {why}. {what}")),
        };
        Ok(Need { files, ..need(key, title_of(key), status, detail) })
    }

    async fn merge_workflow(
        &self,
        main: &Installation,
        repo: &Repo,
        at: &Snapshot,
        (key, merging): (&str, Merging<'_>),
        options: &Object,
    ) -> Result<Need> {
        let user = |detail: String| Ok(need(key, title_of(key), NeedStatus::User, detail));
        let base = if let Merging::Fork(target) = merging { target } else { &at.branch };
        let old = match at.files.get(merging.path()) {
            Some(entry) => main.file_text(repo, &entry.sha).await?.as_deref().and_then(OldMerge::of),
            None => None,
        };
        let options = &old.as_ref().map_or_else(|| options.clone(), |old| old.complete(options));
        let after = match files::after_merge_workflow(&at.files, options) {
            Ok(after) => after,
            Err(question) => return user(question),
        };
        if let Some(name) = &after {
            if !self.has_text(main, repo, at, &format!("{WORKFLOWS}{name}"), "workflow_dispatch").await? {
                return user(format!(
                    "Give {name} the trigger workflow_dispatch: else it cannot be started after a merge."
                ));
            }
        }
        let red = self.red_on(main, repo, at, base).await?;
        if old.is_none() && files::has_merge_files(&at.files, merging) {
            let (there, path) = ("The workflow that merges approved updates is there.", merging.path());
            let mut lacks = Vec::new();
            if let Some(name) = &after {
                let line = format!("AFTER_MERGE: {}", carrier_core::json!(name));
                if !self.has_text(main, repo, at, path, &line).await? {
                    lacks.push(format!("Set {line} and `actions: write` in {path}, so that it starts {name}."));
                }
            }
            let line = files::base_fixes_line();
            let takes_fixes = self.has_text(main, repo, at, path, &line).await?;
            if merging.takes_base_fixes() && !takes_fixes {
                lacks.push(format!(
                    "Set `{line}` in {path}, so that it merges carrier's repairs of {base}; if it does not know that \
                     value, delete the file and let carrier propose it again."
                ));
            }
            if !lacks.is_empty() {
                return user(format!("{there} {}", lacks.join(" ")));
            }
            return match red {
                Some(red) => user(format!("{there} {red}")),
                None => {
                    // Also when somebody wrote that into the file by hand.
                    let also = if takes_fixes {
                        format!(" It merges carrier's repairs of {base}, too.")
                    } else {
                        String::new()
                    };
                    Ok(need(key, title_of(key), NeedStatus::Done, format!("{there}{also}")))
                }
            };
        }
        let ci = match files::ci_workflow(&at.files, options) {
            Ok(ci) => ci,
            Err(question) => return user(question),
        };
        let Some(slug) = self.github.status().await.app_slug.filter(|slug| !slug.is_empty()) else {
            return user("GitHub does not say what carrier's App is called; try again.".into());
        };
        let mut what = format!("They merge an approved update into {base} when {ci} succeeded.");
        if merging.takes_base_fixes() {
            what += " They merge carrier's approved repairs of that branch, too.";
        }
        what += &match &after {
            Some(after) => format!(" Then they start {after}."),
            None => format!(
                " GitHub starts no workflow for such a merge: if one builds or deploys on a push to {base}, name it \
                 under \"{}\".",
                files::AFTER_MERGE.name
            ),
        };
        if matches!(merging, Merging::Fork(_)) {
            what += " GitHub has Actions and schedules switched off in new forks: enable them under Actions.";
        }
        if let Some(red) = red {
            what += &format!(" {red}");
        }
        if let Some(old) = &old {
            // The option has a default, so nobody can tell whether "no" was chosen.
            if old.merges_base_fixes() && matches!(merging, Merging::Updates { base_fixes: false }) {
                what += " It no longer merges repairs of the base branch: choose that option to keep it.";
            }
            what = format!(
                "{} is of an earlier version: it does not check which commit and which branch carrier approved. The \
                 new one replaces it and keeps its settings; if you changed anything else in it, compare them first. \
                 {what}",
                merging.path()
            );
        }
        let files = files::merge_files(at, merging, &format!("{slug}[bot]"), &Waits { ci, after }, old.as_ref());
        self.proposable(main, repo, key, files, &what).await
    }

    /// Says which checks fail on `base` already: an update never gets them green.
    async fn red_on(&self, main: &Installation, repo: &Repo, at: &Snapshot, base: &str) -> Result<Option<String>> {
        let commit = if base == at.branch { at.commit.clone() } else { main.branch_sha(repo, base).await? };
        let slug = self.github.status().await.app_slug.unwrap_or_default();
        // Only a hint: a repository whose checks cannot be read is set up all the same.
        let red = failing(main, repo, &commit, &slug).await.unwrap_or_default();
        Ok((!red.is_empty()).then(|| {
            format!(
                "These checks fail on {base} now: {}. While the workflow that has to succeed is among them, nothing is \
                 merged by itself, and a person has to merge.",
                red.join(", ")
            )
        }))
    }

    async fn has_text(
        &self,
        main: &Installation,
        repo: &Repo,
        at: &Snapshot,
        path: &str,
        wanted: &str,
    ) -> Result<bool> {
        let Some(entry) = at.files.get(path) else { return Ok(false) };
        Ok(main.file_text(repo, &entry.sha).await?.is_some_and(|text| text.contains(wanted)))
    }
}

fn unknown(key: &str, why: &str) -> Need {
    need(key, title_of(key), NeedStatus::User, why)
}

fn title_of(key: &str) -> &'static str {
    match key {
        "dependabot" => "Dependabot",
        FORK_MERGE => "Merging updates of forks",
        _ => "Merging approved updates",
    }
}

fn dependabot(at: &Snapshot) -> Need {
    let with = |status, detail: &str| need("dependabot", title_of("dependabot"), status, detail);
    if files::has_dependabot(&at.files) {
        return with(NeedStatus::Done, "dependabot.yml is there.");
    }
    match files::dependabot(&at.files) {
        Some(file) => {
            let files: Vec<ProposedFile> = vec![file];
            Need { files, ..with(NeedStatus::Carrier, "carrier can propose a dependabot.yml for what it found.") }
        }
        None => with(NeedStatus::User, "carrier found nothing Dependabot could update; add .github/dependabot.yml."),
    }
}

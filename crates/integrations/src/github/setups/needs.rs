//! The prerequisites `setups.yaml` names, and how they stand.

use carrier_core::integrations::McpAuth;
use carrier_core::{Error, Object, Result};
use carrier_workflow::packs::setups::{Need, NeedStatus, ProposedFile, Scope};

use super::files::{self, Merging, Snapshot, Waits, WORKFLOWS};
use super::forks::Forks;
use super::{GitHubSetups, WORKFLOWS_APP};
use crate::github::api::{Installation, Repo};
use crate::github::apps::Needs;
use crate::github::manifest::{APP_PERMISSIONS, OPTIONAL_PERMISSIONS};
use crate::github::policy::any_glob;
use crate::github::readiness::failing;
use crate::shared::http::Health;
use crate::shared::json::text;

/// The tool server the shipped agents and workflows use.
const TOOL_SERVER: &str = "github";
/// The merge workflow in forks whose branch carrier does not write to.
const FORK_MERGE: &str = "fork_merge_workflow";

/// A repository and the prerequisites that are files in it.
pub(super) struct Place<'a> {
    pub target: &'a str,
    pub keys: Vec<&'a str>,
    /// Of a fork.
    merged_into: Option<&'a str>,
}

/// Where files can be missing: in what was selected, and in the forks. A
/// repository may be both and still gets one proposal.
pub(super) fn places<'a>(keys: &[&'a str], scope: &'a Scope, forks: &'a Forks) -> Vec<Place<'a>> {
    let wanted: Vec<&str> =
        keys.iter().copied().filter(|key| matches!(*key, "dependabot" | "merge_workflow")).collect();
    let mut places: Vec<Place<'_>> = Vec::new();
    if !wanted.is_empty() {
        let place = |target| Place { target, keys: wanted.clone(), merged_into: None };
        places.extend(scope.targets.iter().map(|target| place(target.as_str())));
    }
    for fork in forks.updated().filter(|_| keys.contains(&FORK_MERGE)) {
        let Some(branch) = fork.merged_into.as_deref() else { continue };
        match places.iter_mut().find(|place| place.target == fork.repo) {
            Some(place) => {
                place.keys.push(FORK_MERGE);
                place.merged_into = Some(branch);
            }
            None => places.push(Place { target: &fork.repo, keys: vec![FORK_MERGE], merged_into: Some(branch) }),
        }
    }
    places
}

/// What one branch of a repository needs.
pub(super) struct Plan {
    pub at: Snapshot,
    pub needs: Vec<Need>,
}

pub(super) fn need(key: &str, title: &str, status: NeedStatus, detail: impl Into<String>) -> Need {
    Need {
        key: key.to_owned(),
        target: None,
        title: title.to_owned(),
        status,
        required: false,
        detail: detail.into(),
        link: None,
        files: Vec::new(),
    }
}

fn required(need: Need) -> Need {
    Need { required: true, ..need }
}

impl GitHubSetups {
    /// The forks `scope` chooses, if one of `keys` is about them.
    pub(super) async fn forks_of(&self, keys: &[&str], scope: &Scope) -> Result<Forks> {
        if keys.contains(&"forks") || keys.contains(&FORK_MERGE) {
            self.forks(&scope.options).await
        } else {
            Ok(Forks::default())
        }
    }

    pub(super) async fn look(&self, keys: &[&str], scope: &Scope) -> Result<Vec<Need>> {
        let mut needs = Vec::new();
        let forks = self.forks_of(keys, scope).await?;
        // Forks find themselves; the others were selected.
        let mut targets = scope.targets.clone();
        targets.extend(forks.updated().map(|fork| fork.repo.clone()).filter(|repo| !scope.targets.contains(repo)));
        for key in keys {
            match *key {
                "app" => needs.push(self.app().await),
                "repositories" => needs.push(self.repositories().await?),
                "permissions" => needs.extend(self.permissions(&targets).await?),
                "tool_server" => needs.push(self.tool_server().await),
                "researcher" => needs.extend(self.researcher(&scope.targets).await?),
                "workflows_app" => needs.extend(self.workflows_app(&targets).await?),
                "reruns" => needs.extend(self.reruns(&targets).await?),
                "forks" => needs.extend(forks.needs()),
                // These are about the files of each repository; see below.
                "dependabot" | "merge_workflow" | FORK_MERGE => {}
                other => return Err(Error::internal(format!("setups.yaml names the unknown prerequisite '{other}'"))),
            }
        }
        for place in places(keys, scope, &forks) {
            needs.extend(self.files(&place, &scope.options).await);
        }
        Ok(needs)
    }

    async fn app(&self) -> Need {
        let title = "GitHub App";
        let status = self.github.status().await.status;
        required(match status.status {
            Health::Ok => need("app", title, NeedStatus::Done, "carrier can act as its GitHub App."),
            Health::NotConfigured => {
                need("app", title, NeedStatus::User, "Create or enter carrier's GitHub App on the GitHub page.")
            }
            Health::Unavailable => {
                let why = status.detail.unwrap_or_default();
                need("app", title, NeedStatus::User, format!("carrier cannot act as its GitHub App: {why}"))
            }
        })
    }

    async fn repositories(&self) -> Result<Need> {
        let title = "Access to repositories";
        let connected = self.github.installations().await?;
        Ok(required(if connected.iter().any(|i| !i.details.suspended) {
            need("repositories", title, NeedStatus::Done, "The App is installed and connected to carrier.")
        } else {
            let detail = "Install the App on your repositories with the button on the GitHub page.";
            need("repositories", title, NeedStatus::User, detail)
        }))
    }

    /// One row, or one for each repository whose installation lacks something.
    async fn permissions(&self, targets: &[String]) -> Result<Vec<Need>> {
        let title = "Permissions of the App";
        let mut lacking = Vec::new();
        for target in targets {
            let asked = std::slice::from_ref(target);
            // Unknown until GitHub answers; it refuses what is not granted.
            let Some(granted) = self.github.granted_permissions(asked).await else { continue };
            let has = |(name, level): &&(&str, &str)| {
                let given = granted.get(*name).map(String::as_str);
                given == Some(level) || given == Some("write") || *name == "vulnerability_alerts"
            };
            let missing: Vec<String> =
                APP_PERMISSIONS.iter().filter(|p| !has(p)).map(|(name, level)| format!("{name}: {level}")).collect();
            if missing.is_empty() {
                continue;
            }
            let detail = format!("Give the App {} on GitHub and accept the change there.", missing.join(", "));
            lacking.push(Need {
                target: Some(target.clone()),
                link: self.installation_page(target).await?,
                ..required(need("permissions", title, NeedStatus::User, detail))
            });
        }
        if lacking.is_empty() {
            let detail = if targets.is_empty() { "Checked for the repositories you select." } else { "Complete." };
            lacking.push(need("permissions", title, NeedStatus::Done, detail));
        }
        Ok(lacking)
    }

    /// Whether carrier may let GitHub run checks again.
    async fn reruns(&self, targets: &[String]) -> Result<Vec<Need>> {
        let title = "Running checks again";
        let mut rows = Vec::new();
        for target in targets {
            // Unknown until GitHub answers, as for the other permissions.
            let Some(granted) = self.github.granted_permissions(std::slice::from_ref(target)).await else { continue };
            if OPTIONAL_PERMISSIONS.iter().all(|(name, level)| granted.get(*name).is_some_and(|given| given == level)) {
                continue;
            }
            let detail = "Give the App actions: write on GitHub and accept the change there. Then carrier can run the \
                          checks of the base branch again when a pull request fails for no reason of its own. Without \
                          it everything works, but a coder has to find out that the base branch is broken.";
            rows.push(Need {
                target: Some(target.clone()),
                link: self.installation_page(target).await?,
                ..need("reruns", title, NeedStatus::User, detail)
            });
        }
        if rows.is_empty() {
            let detail = if targets.is_empty() { "Checked for the repositories you select." } else { "Allowed." };
            rows.push(need("reruns", title, NeedStatus::Done, detail));
        }
        Ok(rows)
    }

    /// Tells for which repositories tickets are looked up. Nothing to do: the
    /// step enforces it (see `internal_sources` of `check_mergeable`).
    async fn researcher(&self, targets: &[String]) -> Result<Vec<Need>> {
        let title = "Tickets and internal documents";
        let row = |detail: &str| need("researcher", title, NeedStatus::Done, detail);
        let policy = self.github.policy().await?;
        let mut rows = Vec::new();
        for target in targets {
            // Whatever cannot be read counts as public, for the step, too.
            let private = async {
                let main = self.github.client_for("", target).await?;
                let view = main.get(&format!("/repos/{target}"), "reading the repository").await?;
                Ok::<_, Error>(view["private"] == true)
            };
            if private.await.unwrap_or(false) {
                continue;
            }
            let detail = if any_glob(&policy.research_in_public_repos, target) {
                "Everybody can read this repository, and research_in_public_repos allows an agent with the role \
                 researcher all the same: what it finds can be published in a comment."
            } else {
                "Everybody may read this repository, so no agent with the role researcher is asked here: what it finds \
                 could be published in a comment. research_in_public_repos in the GitHub policy allows it."
            };
            rows.push(Need { target: Some(target.clone()), ..row(detail) });
        }
        if rows.is_empty() {
            rows.push(row(
                "An agent with the role researcher, if you have one, is asked in private repositories, for pull \
                 requests that people opened from a branch of the repository.",
            ));
        }
        Ok(rows)
    }

    async fn installation_page(&self, target: &str) -> Result<Option<String>> {
        let owner = target.split('/').next().unwrap_or_default();
        let all = self.github.installations().await?;
        let found = all.into_iter().find(|i| i.details.account.eq_ignore_ascii_case(owner));
        Ok(found.map(|i| i.details.html_url).filter(|url| !url.is_empty()))
    }

    async fn tool_server(&self) -> Need {
        let title = "GitHub tools for agents";
        let server = self.mcp.get(TOOL_SERVER).filter(|upstream| upstream.server.auth == McpAuth::GithubApp);
        required(if server.is_none() {
            let detail = "Add the MCP server `github` with `auth: github_app` to MCP_INTEGRATIONS of the deployment \
                          (see docs/github.md).";
            need("tool_server", title, NeedStatus::User, detail)
        } else if !self.broker_enabled {
            let detail = "Set MCP_BROKER_ENABLED=true in the deployment: only the broker can keep a reviewer from \
                          writing.";
            need("tool_server", title, NeedStatus::User, detail)
        } else {
            need("tool_server", title, NeedStatus::Done, "Agents reach GitHub through carrier's credential broker.")
        })
    }

    /// Whether the App for workflow files can write to `target`; else why not.
    async fn workflows_writer(&self, main: &Installation, repo: &Repo) -> Result<Result<Installation, String>> {
        Ok(self.github.writer(Some(WORKFLOWS_APP), main, repo, &Needs::WORKFLOWS).await?)
    }

    async fn workflows_app(&self, targets: &[String]) -> Result<Vec<Need>> {
        let title = "App for workflow files";
        let without = "Without it a person has to change files in .github/workflows.";
        if !self.github.app_names().await?.iter().any(|name| name == WORKFLOWS_APP) {
            let detail = format!(
                "Create another GitHub App named `{WORKFLOWS_APP}` with Contents and Workflows: write on the GitHub \
                 page. {without}"
            );
            return Ok(vec![need("workflows_app", title, NeedStatus::User, detail)]);
        }
        let link = self.github.describe_app(WORKFLOWS_APP).await?.fields.install_url;
        let mut lacking = Vec::new();
        for target in targets {
            let repo = Repo::parse(target)?;
            let main = self.github.client_for("", target).await?;
            if let Err(why) = self.workflows_writer(&main, &repo).await? {
                lacking.push(Need {
                    target: Some(target.clone()),
                    link: link.clone(),
                    ..need("workflows_app", title, NeedStatus::User, format!("{why}. {without}"))
                });
            }
        }
        if lacking.is_empty() {
            lacking.push(need("workflows_app", title, NeedStatus::Done, "carrier may change workflow files with it."));
        }
        Ok(lacking)
    }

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
    async fn files(&self, place: &Place<'_>, options: &Object) -> Vec<Need> {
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
        if files::has_merge_files(&at.files, merging) {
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
        let files = files::merge_files(at, merging, &format!("{slug}[bot]"), &Waits { ci, after });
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

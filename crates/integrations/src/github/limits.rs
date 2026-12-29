//! What an additional App may be used for: by which workflows, in which
//! repositories and on which branches.
//!
//! Super admins set the limits; whoever edits a workflow chooses its App. So
//! they are held against every write when it happens ([`GitHub::permit`], which
//! only [`GitHub::writer`] calls), and against what GitHub says about the pull
//! request then, not against what the workflow says. What is not known counts
//! as denied where a limit is about it.
//!
//! They belong to the name of an App and are stored apart from its settings:
//! saving, replacing or removing those does not lift them.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use carrier_core::model::{WorkflowDefinition, WorkflowRef};
use carrier_core::ports::{glob_match, Repository};
use carrier_core::{json, Error, Result, Value};
use serde::{Deserialize, Serialize};

use super::api::{Installation, Repo};
use super::policy::any_glob;
use super::settings::GitHub;
use crate::shared::http::{ApiError, ApiResult};
use crate::shared::json::text;
use crate::shared::settings::{IntegrationDoc, Overrides};

/// Id of the limits in the `integrations` collection, before the App's name.
const STORED: &str = "github_app_limits:";
const MAX_ENTRIES: usize = 200;
const MAX_PATTERN: usize = 256;

/// One entry of a list. It is about a write that every field given fits, one
/// of its globs each; a field left out fits all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AppLimit {
    /// Ids of workflows.
    pub workflows: Vec<String>,
    /// `owner/name`.
    pub repos: Vec<String>,
    /// The base branch of the pull request, or the branch written to.
    pub branches: Vec<String>,
}

/// Body of `PUT /integrations/github/apps/{name}/limits`. Both lists are
/// needed, as both are replaced.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppLimits {
    /// When there are any, one of them must fit.
    pub allow: Vec<AppLimit>,
    /// None of them may fit, whatever `allow` says.
    pub deny: Vec<AppLimit>,
}

/// As stored.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Limits {
    allow: Vec<AppLimit>,
    deny: Vec<AppLimit>,
    /// Which workflows the ids in `allow` meant when they were added: an id is
    /// free again once its workflow is deleted.
    #[serde(default)]
    workflows: BTreeMap<String, WorkflowRef>,
}

/// Who writes instead of the main App, and what for.
#[derive(Debug, Clone, Copy)]
pub(super) struct Use<'a> {
    pub app: &'a str,
    /// The workflow that names the App; `None`: not known, or there is none.
    pub workflow: Option<&'a WorkflowRef>,
    pub place: Place<'a>,
}

/// What is written to. Branches of a pull request are GitHub's to say.
#[derive(Debug, Clone, Copy)]
pub(super) enum Place<'a> {
    /// The pull request (or issue) itself: comments, labels, its merge.
    Pull(u64),
    /// A review that only stands while the base branch is `base`. That one has
    /// to be fine as well: the pull request may get it right after the look.
    Review { number: u64, base: &'a str },
    /// The head branch of the pull request.
    Head(u64),
    /// `written`, for the branch `base`.
    Branch { base: &'a str, written: &'a str },
    /// Whatever the default branch is: a look at what would be possible.
    Default,
    /// Approvals are taken back. No limit stops that: one that is added later
    /// must not keep an approval alive that it forbids.
    TakeBack,
}

/// Why an App cannot write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Unusable {
    /// A limit forbids it.
    Limited(String),
    /// It is not set up for it.
    Lacking(String),
}

impl fmt::Display for Unusable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Limited(why) | Self::Lacking(why)) = self;
        f.write_str(why)
    }
}

impl From<Unusable> for Error {
    fn from(why: Unusable) -> Self {
        match why {
            Unusable::Limited(why) => Self::Forbidden(why),
            Unusable::Lacking(why) => Self::Conflict(why),
        }
    }
}

/// Whether `error` is the refusal of a limit, not GitHub's.
pub(super) fn is_limit(error: &ApiError) -> bool {
    error.status.is_none() && matches!(error.error, Error::Forbidden(_))
}

/// Whether an entry fits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fit {
    No,
    Unknown,
    Yes,
}

/// A write, as the limits see it.
struct Scene<'a> {
    workflow: Option<&'a WorkflowRef>,
    /// As the step names it: perhaps by a name it had before.
    repo: &'a str,
    /// As GitHub names it.
    full_name: Option<String>,
    /// The branches it is for; empty: not known.
    bases: Vec<String>,
    /// Another branch that gets commits.
    written: Option<String>,
}

fn is_glob(pattern: &str) -> bool {
    pattern.contains(['*', '?'])
}

impl AppLimit {
    fn is_empty(&self) -> bool {
        self.workflows.is_empty() && self.repos.is_empty() && self.branches.is_empty()
    }

    /// Whether a denied entry fits: upper and lower case are the same.
    fn denies(&self, scene: &Scene<'_>) -> Fit {
        let known = |patterns: &[String], values: &[&str], is_known: bool| {
            if patterns.is_empty() || values.iter().any(|value| any_glob(patterns, value)) {
                Fit::Yes
            } else if is_known {
                Fit::No
            } else {
                Fit::Unknown
            }
        };
        let id: Vec<&str> = scene.workflow.iter().map(|workflow| workflow.id.as_str()).collect();
        let names: Vec<&str> = scene.full_name.as_deref().into_iter().chain([scene.repo]).collect();
        let branches: Vec<&str> = scene.bases.iter().chain(&scene.written).map(String::as_str).collect();
        let fits = [
            known(&self.workflows, &id, scene.workflow.is_some()),
            known(&self.repos, &names, scene.full_name.is_some()),
            known(&self.branches, &branches, !scene.bases.is_empty()),
        ];
        fits.into_iter().min().unwrap_or(Fit::Yes)
    }

    /// Whether an allowed entry fits. A branch or a workflow that differs in
    /// case is another one.
    fn allows(&self, scene: &Scene<'_>, workflows: &BTreeMap<String, WorkflowRef>) -> bool {
        let exact = |patterns: &[String], value: &str| patterns.iter().any(|pattern| glob_match(pattern, value));
        let is_meant = |workflow: &WorkflowRef| {
            self.workflows.iter().any(|pattern| {
                if is_glob(pattern) {
                    glob_match(pattern, &workflow.id)
                } else {
                    workflows.get(pattern).is_some_and(|meant| meant.is_same(workflow))
                }
            })
        };
        (self.workflows.is_empty() || scene.workflow.is_some_and(is_meant))
            && (self.repos.is_empty() || scene.full_name.as_deref().is_some_and(|name| any_glob(&self.repos, name)))
            && (self.branches.is_empty()
                || !scene.bases.is_empty() && scene.bases.iter().all(|base| exact(&self.branches, base)))
    }
}

impl fmt::Display for AppLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fields = [("workflows", &self.workflows), ("repos", &self.repos), ("branches", &self.branches)];
        let given = fields.iter().filter(|(_, globs)| !globs.is_empty());
        let given: Vec<String> = given.map(|(name, globs)| format!("{name}: {}", globs.join(", "))).collect();
        f.write_str(&given.join("; "))
    }
}

impl fmt::Display for Scene<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.workflow {
            Some(workflow) => write!(f, "workflow '{}'", workflow.id)?,
            None => f.write_str("an unknown workflow")?,
        }
        write!(f, ", {}, ", self.full_name.as_deref().unwrap_or(self.repo))?;
        match &self.bases[..] {
            [] => f.write_str("an unknown branch"),
            bases => write!(f, "branch {}", bases.join(" and ")),
        }
    }
}

impl Limits {
    fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.deny.is_empty()
    }

    /// The limit that forbids it.
    fn refusal(&self, scene: &Scene<'_>) -> Option<String> {
        for entry in &self.deny {
            match entry.denies(scene) {
                Fit::No => {}
                Fit::Yes => return Some(format!("its deny list has an entry for {entry}")),
                Fit::Unknown => {
                    return Some(format!("its deny list has an entry for {entry}, which may be about this: {scene}"))
                }
            }
        }
        if self.allow.is_empty() || self.allow.iter().any(|entry| entry.allows(scene, &self.workflows)) {
            return None;
        }
        let meant = scene.workflow.and_then(|now| Some((now, self.workflows.get(&now.id)?)));
        let hint = match meant {
            Some((now, meant)) if !meant.is_same(now) => {
                ". The workflow with this id is not the one that was allowed, which was deleted: take the id off the \
                 list, save, and add it again if this one may use the App"
            }
            _ => "",
        };
        Some(format!("its allow list has no entry for {scene}{hint}"))
    }
}

/// `entries` without blanks and repetitions, or what is wrong with them.
fn cleaned(list: &str, entries: &[AppLimit]) -> Result<Vec<AppLimit>> {
    let invalid = |why: String| Err(Error::Invalid(format!("{list}: {why}")));
    if entries.len() > MAX_ENTRIES {
        return invalid(format!("at most {MAX_ENTRIES} entries"));
    }
    let clean = |globs: &[String]| {
        let mut seen = BTreeSet::new();
        let globs = globs.iter().map(|glob| glob.trim()).filter(|glob| !glob.is_empty() && seen.insert(*glob));
        globs.map(str::to_owned).collect::<Vec<_>>()
    };
    let mut kept = Vec::new();
    for entry in entries {
        let entry = AppLimit {
            workflows: clean(&entry.workflows),
            repos: clean(&entry.repos),
            branches: clean(&entry.branches),
        };
        if entry.is_empty() {
            return invalid("an entry names no workflows, repos or branches".into());
        }
        let all = entry.workflows.iter().chain(&entry.repos).chain(&entry.branches);
        if all.clone().count() > MAX_ENTRIES || all.clone().any(|glob| glob.len() > MAX_PATTERN) {
            return invalid(format!("an entry has at most {MAX_ENTRIES} globs of at most {MAX_PATTERN} characters"));
        }
        // These would never fit anything, which nobody notices in a deny list.
        if let Some(bad) = entry.repos.iter().find(|repo| repo.split('/').count() != 2) {
            return invalid(format!("repos: '{bad}' is not owner/name"));
        }
        if let Some(bad) = entry.branches.iter().find(|branch| branch.starts_with("refs/")) {
            return invalid(format!("branches: '{bad}' has to be the name of the branch, without refs/heads/"));
        }
        kept.push(entry);
    }
    Ok(kept)
}

impl GitHub {
    fn limits_of(&self, app: &str) -> Overrides {
        Overrides::new(format!("{STORED}{app}"), self.deps.settings.clone(), self.deps.vault.clone())
    }

    /// Read anew each time: a limit counts at once, on every replica.
    async fn limits(&self, app: &str) -> Result<Limits> {
        let Some(doc) = self.limits_of(app).load().await? else { return Ok(Limits::default()) };
        read(&doc).map_err(|error| {
            Error::Forbidden(format!(
                "the limits of the GitHub App '{app}' cannot be read, so it may not be used until a super admin saves \
                 them again: {error}"
            ))
        })
    }

    /// For the settings page; `None` when they cannot be read.
    pub(super) async fn describe_limits(&self, app: &str) -> Result<Option<AppLimits>> {
        match self.limits(app).await {
            Ok(Limits { allow, deny, .. }) => Ok(Some(AppLimits { allow, deny })),
            Err(Error::Forbidden(why)) => {
                tracing::error!(app, why, "GitHub: unreadable limits");
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Replace the limits of an App. `workflows` are the stored ones, which an
    /// allowed id has to be among.
    pub async fn save_app_limits(
        &self,
        name: &str,
        limits: &AppLimits,
        workflows: &dyn Repository<WorkflowDefinition>,
        actor: Option<&str>,
    ) -> Result<()> {
        self.require_app(name).await?;
        let (allow, deny) = (cleaned("allow", &limits.allow)?, cleaned("deny", &limits.deny)?);
        let store = self.limits_of(name);
        store.require_store()?;
        let known = store.load().await?.and_then(|doc| read(&doc).ok()).unwrap_or_default().workflows;
        let mut meant = BTreeMap::new();
        for id in allow.iter().flat_map(|entry| &entry.workflows).filter(|id| !is_glob(id)) {
            // One that is on the list already stays what it was: whoever changes
            // another entry does not know that the workflow was replaced.
            let workflow = match known.get(id) {
                Some(known) => known.clone(),
                None => match workflows.get(id).await? {
                    Some(workflow) => WorkflowRef::from(&workflow),
                    None => return Err(Error::Invalid(format!("allow: workflows: there is no workflow '{id}'"))),
                },
            };
            meant.insert(id.clone(), workflow);
        }
        let Value::Object(fields) = json!(Limits { allow, deny, workflows: meant }) else {
            return Err(Error::internal("limits are not an object"));
        };
        store.save(fields, actor).await
    }

    /// Whether the limits of the App let it write there; the inner error is the
    /// limit that does not. `main` reads.
    pub(super) async fn permit(
        &self,
        wanted: &Use<'_>,
        main: &Installation,
        repo: &Repo,
    ) -> ApiResult<Result<(), String>> {
        if matches!(wanted.place, Place::TakeBack) {
            return Ok(Ok(()));
        }
        let limits = match self.limits(wanted.app).await {
            Ok(limits) => limits,
            Err(Error::Forbidden(why)) => return Ok(Err(why)),
            Err(error) => return Err(error.into()),
        };
        if limits.is_empty() {
            return Ok(Ok(()));
        }
        let scene = scene(wanted, main, repo).await?;
        let refusal = limits.refusal(&scene);
        if let Some(why) = &refusal {
            tracing::warn!(app = wanted.app, repo = repo.as_str(), %scene, why, "GitHub: a limit stopped an App");
        }
        let app = wanted.app;
        Ok(refusal.map_or(Ok(()), |why| Err(format!("the GitHub App '{app}' may not be used here: {why}"))))
    }
}

fn read(doc: &IntegrationDoc) -> serde_json::Result<Limits> {
    doc.parse()
}

/// What GitHub says about the place at this moment.
async fn scene<'a>(wanted: &Use<'a>, main: &Installation, repo: &'a Repo) -> ApiResult<Scene<'a>> {
    let given = |name: String| Some(name).filter(|name| !name.is_empty());
    let mut scene =
        Scene { workflow: wanted.workflow, repo: repo.as_str(), full_name: None, bases: Vec::new(), written: None };
    if let Place::Pull(number) | Place::Head(number) | Place::Review { number, .. } = wanted.place {
        match main.pull(repo, number).await {
            Ok(pr) => {
                scene.full_name = given(text(&pr["base"]["repo"]["full_name"]));
                scene.bases.extend(given(text(&pr["base"]["ref"])));
                if matches!(wanted.place, Place::Head(_)) {
                    scene.written = given(text(&pr["head"]["ref"]));
                }
            }
            // An issue, which is about no branch.
            Err(error) if error.is(404) => {}
            Err(error) => return Err(error),
        }
    }
    let view = match (&wanted.place, &scene.full_name) {
        (Place::Pull(_) | Place::Head(_) | Place::Review { .. }, Some(_)) => Value::Null,
        _ => main.get(&format!("/repos/{}", repo.as_str()), "reading the repository").await?,
    };
    scene.full_name = scene.full_name.or_else(|| given(text(&view["full_name"])));
    match wanted.place {
        Place::Default => scene.bases.extend(given(text(&view["default_branch"]))),
        Place::Branch { base, written } => {
            scene.bases.extend(given(base.to_owned()));
            scene.written = given(written.to_owned());
        }
        Place::Review { base, .. } if !scene.bases.is_empty() && !base.is_empty() && scene.bases[0] != base => {
            scene.bases.push(base.to_owned());
        }
        _ => {}
    }
    Ok(scene)
}

#[cfg(test)]
#[path = "limits_tests.rs"]
mod tests;

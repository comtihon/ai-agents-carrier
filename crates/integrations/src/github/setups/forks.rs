//! The forks the setup "Keep forks up to date" is about, and what stands in
//! the way of each.

use carrier_core::{Error, Object, Result};
use carrier_workflow::packs::setups::{Need, NeedStatus};
use futures::stream::{self, StreamExt};

use super::needs::need;
use super::GitHubSetups;
use crate::github::api::Repo;
use crate::github::forks::{Chosen, Selection};

/// Forks that are looked at at the same time.
const AT_ONCE: usize = 8;
const TITLE: &str = "Fork";

/// A fork as the options describe it.
pub(super) struct ChosenFork {
    pub repo: String,
    /// The branch the update is merged into by others than carrier; `None`
    /// when carrier may move it itself, or leaves the fork alone.
    pub merged_into: Option<String>,
    is_updated: bool,
    row: Need,
}

/// The forks and the rows about them.
#[derive(Default)]
pub(super) struct Forks {
    pub all: Vec<ChosenFork>,
    others: Vec<Need>,
}

impl Forks {
    /// Those carrier works on.
    pub fn updated(&self) -> impl Iterator<Item = &ChosenFork> {
        self.all.iter().filter(|fork| fork.is_updated)
    }

    pub fn needs(&self) -> Vec<Need> {
        self.all.iter().map(|fork| fork.row.clone()).chain(self.others.iter().cloned()).collect()
    }
}

fn row(status: NeedStatus, detail: impl Into<String>) -> Need {
    need("forks", TITLE, status, detail)
}

/// New forks have issues switched off.
fn without_issues(row: Need) -> Need {
    let detail = format!(
        "{} Switch issues on in the settings of the repository: carrier asks there when upstream changes files that \
         GitHub Actions run.",
        row.detail
    );
    Need { status: NeedStatus::User, detail, ..row }
}

impl GitHubSetups {
    /// Look at the forks `options` choose.
    pub(super) async fn forks(&self, options: &Object) -> Result<Forks> {
        let field = |name: &str, key: &str| Some((name.to_owned(), options.get(key).filter(|v| !v.is_null())?.clone()));
        let fields = [("mode", "forks_mode"), ("repositories", "forks"), ("settings", "fork_settings")];
        let selection = Selection::of(&fields.into_iter().filter_map(|(name, key)| field(name, key)).collect())?;
        if !self.github.config().await?.is_some() {
            return Ok(Forks::default());
        }
        let (chosen, silent) = selection.chosen(&self.github).await?;
        let asked = selection.is_listed_only();
        let mut others: Vec<Need> = silent
            .into_iter()
            .map(|why| row(NeedStatus::User, format!("GitHub lists no repositories of {why}")))
            .collect();
        if chosen.is_empty() && others.is_empty() {
            others.push(if asked {
                Need { required: true, ..row(NeedStatus::User, "List at least one fork (option forks).") }
            } else {
                row(NeedStatus::User, "The App is installed on no fork yet. Install it on those carrier shall update.")
            });
        }
        let looked = stream::iter(chosen).map(|chosen| self.fork(&selection, chosen)).buffered(AT_ONCE);
        Ok(Forks { all: looked.collect().await, others })
    }

    async fn fork(&self, selection: &Selection, chosen: Chosen) -> ChosenFork {
        let of = |merged_into, is_updated, row: Need| {
            let row = Need { target: Some(chosen.repo.clone()), ..row };
            ChosenFork { repo: chosen.repo.clone(), merged_into, is_updated, row }
        };
        // Without this, a name that is no fork would never be noticed.
        let useless = |why: &str| of(None, false, Need { required: chosen.listed, ..row(NeedStatus::User, why) });
        let looked = async {
            let repo = Repo::parse(&chosen.repo)?;
            let client = self.github.client_for("", repo.as_str()).await?;
            let fork = match selection.read(&client, &repo).await? {
                Ok(fork) => fork,
                Err(why) => return Ok(useless(&format!("carrier cannot keep it up to date: {why}."))),
            };
            let lag = match fork.lag(&client).await? {
                Ok(lag) => lag,
                Err(why) => return Ok(useless(&format!("{why}."))),
            };
            if !chosen.listed && !lag.has_changes {
                let detail = "It has no changes of its own and is left alone. List it to update it as well.";
                return Ok(of(None, false, row(NeedStatus::Done, detail)));
            }
            let what =
                format!("{} gets what is new in {}; it lacks {} commits now.", fork.target, fork.origin(), lag.behind);
            let with_issues = |row: Need| if fork.has_issues { row } else { without_issues(row) };
            if fork.is_writable(&client).await? {
                let detail = format!("{what} carrier moves the branch when the merge is validated.");
                return Ok(of(None, true, with_issues(row(NeedStatus::Done, detail))));
            }
            let detail = format!(
                "{what} carrier never writes to this branch: it opens a pull request, which a person merges, or the \
                 workflow for approved updates."
            );
            let merged_into = Some(fork.target.clone());
            Ok::<_, Error>(if fork.allows_merge_commits {
                of(merged_into, true, with_issues(row(NeedStatus::Done, detail)))
            } else {
                let detail = format!(
                    "{detail} Allow merge commits in the settings of the repository first: after a squash or rebase \
                     every update would conflict again."
                );
                of(merged_into, true, with_issues(row(NeedStatus::User, detail)))
            })
        };
        looked.await.unwrap_or_else(|error| of(None, false, row(NeedStatus::User, error.to_string())))
    }
}

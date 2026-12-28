//! What a merge does to workflow files, and whether a tree has just that.

use std::collections::BTreeSet;

use super::change::{is_workflow, workflows_differ};
use super::tree::Commits;
use super::Tree;
use crate::github::api::{Installation, Repo};
use crate::shared::http::ApiResult;

/// The files of the commits of a merge.
pub(super) struct Sides {
    pub last: Tree,
    pub ours: Tree,
    pub theirs: Tree,
}

impl Sides {
    /// `None` when GitHub does not list all files.
    pub async fn of(client: &Installation, repo: &Repo, commits: &Commits) -> ApiResult<Option<Self>> {
        let trees = tokio::try_join!(
            client.tree(repo, &commits.base),
            client.tree(repo, &commits.ours),
            client.tree(repo, &commits.theirs)
        )?;
        let (Some((_, last)), Some((_, ours)), Some((_, theirs))) = trees else { return Ok(None) };
        Ok(Some(Self { last, ours, theirs }))
    }

    /// Whether the base branch changed workflow files since the last common
    /// commit, so that the merge brings them to the pull request.
    pub fn brings_workflows(&self) -> bool {
        workflows_differ(&self.last, &self.theirs)
    }

    /// Whether a merge commit made by carrier has workflow files that differ
    /// from one of its parents. GitHub takes those only from an App that may
    /// write them.
    pub fn touches_workflows(&self) -> bool {
        self.brings_workflows() || workflows_differ(&self.ours, &self.theirs)
    }

    /// Whether `now`, another commit of the base branch, has its workflow files.
    pub fn has_workflows_of(&self, now: &Tree) -> bool {
        !workflows_differ(&self.theirs, now)
    }

    /// Refuse a merged tree unless every workflow file in it is that of the
    /// side that changed it.
    pub fn check(&self, merged: &Tree) -> Result<(), String> {
        let trees = [&self.last, &self.ours, &self.theirs, merged];
        let paths: BTreeSet<&String> =
            trees.into_iter().flat_map(Tree::keys).filter(|path| is_workflow(path)).collect();
        for path in paths {
            let [last, ours, theirs, merged] = trees.map(|tree| tree.get(path));
            let expected = if ours == last || ours == theirs {
                theirs
            } else if theirs == last {
                ours
            } else {
                return Err(format!("both sides changed {path}"));
            };
            if merged != expected {
                return Err(format!("{path} would be neither the base branch's nor the pull request's version"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::sync::Entry;

    const CI: &str = ".github/workflows/ci.yml";

    fn tree(files: &[(&str, &str)]) -> Tree {
        let entry = |sha: &str| Entry { mode: "100644".into(), kind: "blob".into(), sha: sha.into() };
        files.iter().map(|(path, sha)| ((*path).to_owned(), entry(sha))).collect()
    }

    #[test]
    fn a_merged_tree_has_the_workflows_of_the_side_that_changed_them() {
        let old = tree(&[(CI, "1"), ("a", "1")]);
        let new = tree(&[(CI, "2"), ("a", "1")]);
        let none = tree(&[("a", "1")]);
        for (last, ours, theirs, right) in [
            (&old, &old, &new, &new),
            (&old, &new, &old, &new),
            (&old, &new, &new, &new),
            (&old, &old, &none, &none),
            (&none, &none, &new, &new),
            (&none, &new, &none, &new),
        ] {
            let sides = Sides { last: last.clone(), ours: ours.clone(), theirs: theirs.clone() };
            assert!(sides.touches_workflows());
            for merged in [&old, &new, &none] {
                assert_eq!(sides.check(merged).is_ok(), merged == right, "{merged:?}");
            }
            let mut more = right.clone();
            more.insert(".GitHub/workflows/more.yml".into(), old[CI].clone());
            assert!(sides.check(&more).is_err());
            let mut code = right.clone();
            code.insert("a".into(), new[CI].clone());
            assert_eq!(sides.check(&code), Ok(()), "other files are not its business");
            if let Some(mut entry) = right.get(CI).cloned() {
                entry.mode = "100755".into();
                let mut executable = right.clone();
                executable.insert(CI.into(), entry);
                assert!(sides.check(&executable).is_err());
            }
        }
        let sides = Sides { last: old.clone(), ours: new, theirs: tree(&[(CI, "3")]) };
        for merged in [&sides.last, &sides.ours, &sides.theirs] {
            assert!(sides.check(merged).is_err(), "in conflict");
        }
    }
}

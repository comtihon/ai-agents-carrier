//! What a merge does to files Actions run, and whether a tree has just that.

use std::collections::BTreeSet;

use super::change::workflows_differ;
use super::git::{Entry, Tree};
use super::tree::{Commits, Merged, Resolution, Resolutions};
use crate::github::api::{Installation, Repo};
use crate::shared::http::{ApiError, ApiResult};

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

    /// The files of all three commits.
    pub fn paths(&self) -> BTreeSet<&String> {
        [&self.last, &self.ours, &self.theirs].into_iter().flat_map(Tree::keys).collect()
    }

    /// A file in the last common commit, `ours` and `theirs`.
    pub fn versions(&self, path: &str) -> [Option<&Entry>; 3] {
        [&self.last, &self.ours, &self.theirs].map(|tree| tree.get(path))
    }

    /// Refuse a merged tree unless every file `is_meant` picks is that of the
    /// side that was `decided`, else of the side that changed it.
    pub fn check(&self, merged: &Tree, is_meant: impl Fn(&str) -> bool, decided: &Resolutions) -> Result<(), String> {
        for path in self.paths().into_iter().chain(merged.keys()).filter(|path| is_meant(path)) {
            let [last, ours, theirs] = self.versions(path);
            let expected = match decided.get(path) {
                Some(Resolution::Ours) => ours,
                Some(Resolution::Theirs) => theirs,
                _ if ours == last || ours == theirs => theirs,
                _ if theirs == last => ours,
                _ => return Err(format!("both sides changed {path}")),
            };
            if merged.get(path) != expected {
                return Err(format!("{path} would be neither the base branch's nor the pull request's version"));
            }
        }
        Ok(())
    }
}

/// Commit `merged` with both sides as parents and move `branch` there, after
/// `check` saw the files GitHub really has in it. The commit; the inner error
/// is what `check` said, and nothing was committed then.
pub(super) async fn commit_checked(
    (client, writer): (&Installation, &Installation),
    repo: &Repo,
    branch: &str,
    commits: &Commits,
    (merged, message): (&Merged, &str),
    check: impl Fn(&Tree) -> Result<(), String>,
) -> ApiResult<Result<String, String>> {
    let tree = merged.create(writer, repo).await?;
    let files = client.files_of(repo, &tree).await?;
    if let Err(why) = files.map_or_else(|| Err("GitHub does not list all its files".into()), |files| check(&files)) {
        tracing::warn!(repo = repo.as_str(), branch, tree, why, "GitHub: a merge was not committed");
        return Ok(Err(why));
    }
    let commit = writer.create_commit(repo, message, &tree, &[&commits.ours, &commits.theirs]).await?;
    // GitHub would also accept the commit for a branch that was set back.
    let now = client.branch_sha(repo, branch).await?;
    if now != commits.ours {
        return Err(ApiError::refused(409, format!("the branch is at {now} now")));
    }
    writer.move_branch(repo, branch, &commit).await?;
    Ok(Ok(commit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::sync::change::is_workflow;

    const CI: &str = ".github/workflows/ci.yml";

    fn tree(files: &[(&str, &str)]) -> Tree {
        let entry = |sha: &str| Entry { mode: "100644".into(), kind: "blob".into(), sha: sha.into() };
        files.iter().map(|(path, sha)| ((*path).to_owned(), entry(sha))).collect()
    }

    #[test]
    fn a_merged_tree_has_the_workflows_of_the_side_that_changed_them() {
        let none_decided = Resolutions::new();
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
                assert_eq!(sides.check(merged, is_workflow, &none_decided).is_ok(), merged == right, "{merged:?}");
            }
            let mut more = right.clone();
            more.insert(".GitHub/workflows/more.yml".into(), old[CI].clone());
            assert!(sides.check(&more, is_workflow, &none_decided).is_err());
            let mut code = right.clone();
            code.insert("a".into(), new[CI].clone());
            assert_eq!(sides.check(&code, is_workflow, &none_decided), Ok(()), "other files are not its business");
            if let Some(mut entry) = right.get(CI).cloned() {
                entry.mode = "100755".into();
                let mut executable = right.clone();
                executable.insert(CI.into(), entry);
                assert!(sides.check(&executable, is_workflow, &none_decided).is_err());
            }
        }
        let sides = Sides { last: old.clone(), ours: new, theirs: tree(&[(CI, "3")]) };
        for merged in [&sides.last, &sides.ours, &sides.theirs] {
            assert!(sides.check(merged, is_workflow, &none_decided).is_err(), "in conflict");
        }
        // Unless somebody decided whose version counts, even if only one side changed it.
        for (side, right) in [(Resolution::Ours, &sides.ours), (Resolution::Theirs, &sides.theirs)] {
            let decided = Resolutions::from([(CI.to_owned(), side)]);
            for merged in [&sides.last, &sides.ours, &sides.theirs] {
                assert_eq!(sides.check(merged, is_workflow, &decided).is_ok(), merged == right);
            }
        }
        let sides = Sides { last: old.clone(), ours: old.clone(), theirs: none };
        let decided = Resolutions::from([(CI.to_owned(), Resolution::Ours)]);
        assert!(
            sides.check(&old, is_workflow, &decided).is_ok()
                && sides.check(&sides.theirs, is_workflow, &decided).is_err()
        );
    }
}

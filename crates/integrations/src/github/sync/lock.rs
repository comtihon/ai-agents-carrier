//! Merging lock files package by package.
//!
//! A lock file is a solution: which versions fit together was found out by a
//! resolver, and only parts of what it knew are in the file. So a merge is only
//! taken when each package in it, together with the exact version of everything
//! it depends on, is in one of the two files that were resolved. Where a
//! package from one side would meet a version from the other, a resolver must
//! decide.

use std::collections::{BTreeMap, BTreeSet};

use super::{cargo_lock, npm_lock, uv_lock};

/// Merges the texts before, ours, theirs; the error says why not.
type Merge = fn([&str; 3]) -> Result<String, String>;

/// The merger for a file name; `None` when it is not a known lock file.
pub(super) fn merger(name: &str) -> Option<Merge> {
    match name {
        "Cargo.lock" => Some(cargo_lock::merge),
        "uv.lock" => Some(uv_lock::merge),
        "package-lock.json" => Some(npm_lock::merge),
        // Merged line by line they could hold a solution nobody checked.
        "yarn.lock"
        | "pnpm-lock.yaml"
        | "poetry.lock"
        | "npm-shrinkwrap.json"
        | "bun.lock"
        | "Gemfile.lock"
        | "composer.lock"
        | "go.sum"
        | "Pipfile.lock"
        | "pdm.lock"
        | "Podfile.lock" => Some(|_| Err("carrier cannot merge this kind of lock file".into())),
        _ => None,
    }
}

pub(super) const UNREADABLE: &str = "it has a format carrier does not know";

pub(super) fn undecided(package: &str) -> String {
    format!("both sides changed '{package}' in different ways")
}

/// Who depends on what, each with everything that decides whether they fit.
#[derive(Debug, Default)]
pub(super) struct Links {
    pub pairs: BTreeSet<(String, String)>,
    /// Package key → keys of its dependencies.
    pub needs: BTreeMap<String, BTreeSet<String>>,
}

impl Links {
    /// Every pair of `merged` must have been resolved by one of the sides.
    pub fn verify(merged: &Self, ours: &Self, theirs: &Self) -> Result<(), String> {
        let known = |pair: &&(String, String)| ours.pairs.contains(*pair) || theirs.pairs.contains(*pair);
        match merged.pairs.iter().find(|pair| !known(pair)) {
            None => Ok(()),
            Some((user, used)) => Err(format!("no resolver has checked that '{user}' works with '{used}'")),
        }
    }

    /// Packages that `roots` need, directly or not.
    pub fn reachable(&self, roots: impl IntoIterator<Item = String>) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut open: Vec<String> = roots.into_iter().collect();
        while let Some(key) = open.pop() {
            open.extend(self.needs.get(&key).into_iter().flatten().filter(|k| !found.contains(*k)).cloned());
            found.insert(key);
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::merger;

    #[test]
    fn a_lock_file_without_a_merger_is_never_merged_by_lines() {
        for name in ["yarn.lock", "pnpm-lock.yaml", "poetry.lock"] {
            assert!(merger(name).unwrap()(["a\nb\nc\n", "x\nb\nc\n", "a\nb\ny\n"]).is_err(), "{name}");
        }
        assert!(merger("README.md").is_none());
    }
}

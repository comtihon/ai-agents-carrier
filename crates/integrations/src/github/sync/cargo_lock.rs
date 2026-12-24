//! `Cargo.lock`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use carrier_core::Value;

use super::entries::{compare_versions, merge_one};
use super::lock::{undecided, Links, UNREADABLE};
use super::toml;
use crate::shared::json::items;

const PACKAGE: &str = "[[package]]";

/// Cargo locks one version per name, source and range of compatible versions,
/// so this names a package across updates. A package of the workspace has only
/// a name.
type Key = (String, String, String);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Package {
    version: String,
    source: Option<String>,
    checksum: Option<String>,
    dependencies: BTreeSet<Key>,
}

impl Package {
    fn release(&self) -> (&str, Option<&str>, Option<&str>) {
        (&self.version, self.source.as_deref(), self.checksum.as_deref())
    }
}

struct Lock<'a> {
    /// Everything before the first package.
    header: &'a str,
    packages: BTreeMap<Key, Package>,
}

/// The part of a version that must not change in a compatible update.
fn compatible(version: &str) -> String {
    let parts: Vec<&str> = version.split(['.', '-', '+']).collect();
    let keep = parts.iter().position(|part| *part != "0").map_or(parts.len(), |i| i + 1);
    parts[..keep].join(".")
}

fn key(name: &str, version: &str, source: Option<&str>) -> Key {
    let Some(source) = source else { return (name.to_owned(), String::new(), String::new()) };
    // Behind `#` is the commit.
    let source = source.split('#').next().unwrap_or(source);
    (name.to_owned(), compatible(version), source.to_owned())
}

impl<'a> Lock<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let value = toml::parse(text)?;
        if value.as_object()?.keys().any(|key| !matches!(key.as_str(), "version" | "package")) {
            return None;
        }
        if !matches!(value["version"].as_u64(), Some(3 | 4)) {
            return None;
        }
        let listed = items(&value["package"]);
        let mut names = Vec::new();
        for package in listed {
            let known = ["name", "version", "source", "checksum", "dependencies"];
            if package.as_object()?.keys().any(|key| !known.contains(&key.as_str())) {
                return None;
            }
            let (name, version) = (package["name"].as_str()?, package["version"].as_str()?);
            names.push((name, version, key(name, version, package["source"].as_str())));
        }
        let resolve = |reference: &Value| {
            let mut parts = reference.as_str()?.split(' ');
            let (name, version) = (parts.next()?, parts.next());
            let mut fitting =
                names.iter().filter(|(n, v, _)| *n == name && version.is_none_or(|version| version == *v));
            let found = fitting.next()?;
            fitting.next().is_none().then(|| found.2.clone())
        };
        let mut packages = BTreeMap::new();
        for (package, (_, version, key)) in listed.iter().zip(&names) {
            let field = |name: &str| package[name].as_str().map(str::to_owned);
            let package = Package {
                version: (*version).to_owned(),
                source: field("source"),
                checksum: field("checksum"),
                dependencies: items(&package["dependencies"]).iter().map(resolve).collect::<Option<_>>()?,
            };
            if packages.insert(key.clone(), package).is_some() {
                return None;
            }
        }
        let lock = Self { header: &text[..text.find(PACKAGE)?], packages };
        // What is not written the same way was not understood.
        (lock.render()? == text).then_some(lock)
    }

    fn render(&self) -> Option<String> {
        let mut packages: Vec<_> = self.packages.iter().collect();
        packages.sort_by(|(a, x), (b, y)| {
            let versions = || compare_versions(&x.version, &y.version).unwrap_or_else(|| x.version.cmp(&y.version));
            a.0.cmp(&b.0).then_with(versions).then_with(|| x.source.cmp(&y.source))
        });
        let position: BTreeMap<&Key, usize> = packages.iter().enumerate().map(|(i, (key, _))| (*key, i)).collect();
        let reference = |key: &Key| {
            let version = &self.packages.get(key)?.version;
            let same_name = || self.packages.iter().filter(|(other, _)| other.0 == key.0);
            if same_name().count() == 1 {
                return Some(key.0.clone());
            }
            (same_name().filter(|(_, p)| p.version == *version).count() == 1).then(|| format!("{} {version}", key.0))
        };
        let mut text = self.header.to_owned();
        for (i, (key, package)) in packages.iter().enumerate() {
            let gap = if i == 0 { "" } else { "\n" };
            // Writing to a string cannot fail.
            let _ = writeln!(text, "{gap}{PACKAGE}\nname = \"{}\"\nversion = \"{}\"", key.0, package.version);
            for (name, value) in [("source", &package.source), ("checksum", &package.checksum)] {
                if let Some(value) = value {
                    let _ = writeln!(text, "{name} = \"{value}\"");
                }
            }
            if !package.dependencies.is_empty() {
                let mut dependencies: Vec<&Key> = package.dependencies.iter().collect();
                dependencies.sort_by_key(|key| position.get(key));
                text.push_str("dependencies = [\n");
                for dependency in dependencies {
                    let _ = writeln!(text, " \"{}\",", reference(dependency)?);
                }
                text.push_str("]\n");
            }
        }
        Some(text)
    }

    /// `None` when a dependency is missing.
    fn links(&self) -> Option<Links> {
        let mut links = Links::default();
        let id = |key: &Key, package: &Package| match &package.source {
            Some(source) => format!("{} {} ({source})", key.0, package.version),
            None => key.0.clone(),
        };
        for (key, package) in &self.packages {
            for needed in &package.dependencies {
                let used = self.packages.get(needed)?;
                links.pairs.insert((id(key, package), id(needed, used)));
                links.needs.entry(joined(key)).or_default().insert(joined(needed));
            }
        }
        Some(links)
    }
}

fn joined(key: &Key) -> String {
    format!("{} {} {}", key.0, key.1, key.2)
}

fn both_changed(base: Option<Package>, ours: Package, theirs: Package) -> Result<Package, ()> {
    let base = base.ok_or(());
    let add_up = |base: &Package| {
        let (before, ours, theirs) = (&base.dependencies, &ours.dependencies, &theirs.dependencies);
        let kept = |key: &&Key| (ours.contains(*key) && theirs.contains(*key)) || !before.contains(*key);
        ours.union(theirs).filter(kept).cloned().collect()
    };
    if ours.source.is_none() && theirs.source.is_none() {
        let base = base?;
        let version = merge_one(
            Some(base.version.clone()),
            Some(ours.version.clone()),
            Some(theirs.version.clone()),
            |_, _, _| Err(()),
        )?;
        let dependencies = add_up(&base);
        return Ok(Package { version: version.ok_or(())?, dependencies, ..ours });
    }
    if ours.release() == theirs.release() {
        // Other features: what they need adds up.
        let base = base?;
        let dependencies = add_up(&base);
        return (base.release() == ours.release()).then_some(Package { dependencies, ..ours }).ok_or(());
    }
    let updated_twice = base.is_ok_and(|b| b.release() != ours.release() && b.release() != theirs.release());
    let newer = compare_versions(&ours.version, &theirs.version) == Some(Ordering::Greater);
    (updated_twice && newer).then_some(ours).ok_or(())
}

pub(super) fn merge(texts: [&str; 3]) -> Result<String, String> {
    let [Some(base), Some(ours), Some(theirs)] = texts.map(Lock::parse) else { return Err(UNREADABLE.into()) };
    if ours.header != theirs.header {
        return Err("the two sides were written in different versions of the format".into());
    }
    let keys: BTreeSet<&Key> = ours.packages.keys().chain(theirs.packages.keys()).collect();
    let mut packages = BTreeMap::new();
    for key in keys {
        let of = |side: &Lock<'_>| side.packages.get(key).cloned();
        let package = merge_one(of(&base), of(&ours), of(&theirs), both_changed).map_err(|()| undecided(&key.0))?;
        packages.extend(package.map(|package| (key.clone(), package)));
    }
    let mut merged = Lock { header: ours.header, packages };
    let incomplete = || "a package one side removed is needed by the other".to_owned();
    let links = merged.links().ok_or_else(incomplete)?;
    // Cargo drops what nothing in the workspace needs any more.
    let own = merged.packages.iter().filter(|(_, package)| package.source.is_none()).map(|(key, _)| joined(key));
    let needed = links.reachable(own);
    merged.packages.retain(|key, _| needed.contains(&joined(key)));
    let [links, ours, theirs] = [merged.links(), ours.links(), theirs.links()].map(Option::unwrap_or_default);
    Links::verify(&links, &ours, &theirs)?;
    merged.render().ok_or_else(|| UNREADABLE.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";

    /// `(name, version, dependencies)`; `app` is the workspace's own.
    fn lock(packages: &[(&str, &str, &[&str])]) -> String {
        let block = |(name, version, dependencies): &(&str, &str, &[&str])| {
            let mut text = format!("[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n");
            if *name != "app" {
                text += &format!("source = \"{REGISTRY}\"\nchecksum = \"{name}{version}\"\n");
            }
            if !dependencies.is_empty() {
                let lines: String = dependencies.iter().map(|d| format!(" \"{d}\",\n")).collect();
                text += &format!("dependencies = [\n{lines}]\n");
            }
            text
        };
        let blocks: Vec<String> = packages.iter().map(block).collect();
        format!("# This file is automatically @generated by Cargo.\nversion = 4\n\n{}", blocks.join("\n"))
    }

    fn merged(texts: [&String; 3]) -> Result<String, String> {
        merge(texts.map(String::as_str))
    }

    #[test]
    fn the_lock_file_of_this_repository_is_understood() {
        let text = include_str!("../../../../../Cargo.lock").replace("\r\n", "\n");
        assert_eq!(merge([&text, &text, &text]).as_deref(), Ok(text.as_str()));
    }

    #[test]
    fn updates_of_different_packages_are_combined() {
        let base = lock(&[("app", "0.1.0", &["log", "serde"]), ("log", "0.4.1", &[]), ("serde", "1.0.1", &[])]);
        let ours = lock(&[("app", "0.1.0", &["log", "serde"]), ("log", "0.4.2", &[]), ("serde", "1.0.1", &[])]);
        let theirs = lock(&[
            ("app", "0.2.0", &["log", "serde", "url"]),
            ("log", "0.4.1", &[]),
            ("serde", "1.0.2", &[]),
            ("url", "2.0.0", &["serde"]),
        ]);
        let both = lock(&[
            ("app", "0.2.0", &["log", "serde", "url"]),
            ("log", "0.4.2", &[]),
            ("serde", "1.0.2", &[]),
            ("url", "2.0.0", &["serde"]),
        ]);
        assert_eq!(merged([&base, &ours, &theirs]), Ok(both));
    }

    #[test]
    fn names_with_two_versions_say_which_one() {
        let base = lock(&[("app", "0.1.0", &["a", "syn"]), ("a", "1.0.0", &[]), ("syn", "1.0.0", &[])]);
        let sorted = |a: &str, more: &[(&str, &str, &[&str])]| {
            let mut packages = vec![
                ("a", a, &[][..]),
                ("app", "0.1.0", if more.len() > 1 { &["a", "b", "syn 1.0.0"] } else { &["a", "syn"] }),
            ];
            packages.extend_from_slice(more);
            lock(&packages)
        };
        assert_eq!(merged([&base, &base, &base]), Err(UNREADABLE.into()), "not in cargo's order");
        let base = sorted("1.0.0", &[("syn", "1.0.0", &[])]);
        let ours = sorted("1.0.1", &[("syn", "1.0.0", &[])]);
        let two = [("b", "1.0.0", &["syn 2.0.0"][..]), ("syn", "1.0.0", &[]), ("syn", "2.0.0", &[])];
        assert_eq!(merged([&base, &ours, &sorted("1.0.0", &two)]), Ok(sorted("1.0.1", &two)));
    }

    #[test]
    fn a_package_updated_twice() {
        let at = |v: &'static str| lock(&[("app", "0.1.0", &["log"]), ("log", v, &[])]);
        assert_eq!(merged([&at("0.4.1"), &at("0.4.3"), &at("0.4.2")]), Ok(at("0.4.3")));
        assert_eq!(merged([&at("0.4.1"), &at("0.4.2"), &at("0.4.3")]), Err(undecided("log")));
    }

    #[test]
    fn combinations_nobody_resolved_are_reported() {
        let with = |log: &'static str, user: &'static str| {
            lock(&[("app", "0.1.0", &["log", "user"]), ("log", log, &[]), ("user", user, &["log"])])
        };
        let error = merged([&with("0.4.1", "1.0.0"), &with("0.4.2", "1.0.0"), &with("0.4.1", "1.1.0")]).unwrap_err();
        assert!(error.contains("'user 1.1.0") && error.contains("'log 0.4.2"), "{error}");
        // Removed here, needed there.
        let base = lock(&[("app", "0.1.0", &["old", "user"]), ("old", "1.0.0", &[]), ("user", "1.0.0", &[])]);
        let ours = lock(&[("app", "0.1.0", &["user"]), ("user", "1.0.0", &[])]);
        let theirs = lock(&[("app", "0.1.0", &["old", "user"]), ("old", "1.0.0", &[]), ("user", "1.1.0", &["old"])]);
        assert!(merged([&base, &ours, &theirs]).unwrap_err().contains("needed by the other"));
    }

    #[test]
    fn what_nothing_needs_any_more_is_dropped() {
        let base =
            lock(&[("app", "0.1.0", &["b", "c"]), ("b", "1.0.0", &["z"]), ("c", "1.0.0", &["z"]), ("z", "1.0.0", &[])]);
        let ours =
            lock(&[("app", "0.1.0", &["b", "c"]), ("b", "1.1.0", &[]), ("c", "1.0.0", &["z"]), ("z", "1.0.0", &[])]);
        let theirs =
            lock(&[("app", "0.1.0", &["b", "c"]), ("b", "1.0.0", &["z"]), ("c", "1.1.0", &[]), ("z", "1.0.0", &[])]);
        let expected = lock(&[("app", "0.1.0", &["b", "c"]), ("b", "1.1.0", &[]), ("c", "1.1.0", &[])]);
        assert_eq!(merged([&base, &ours, &theirs]), Ok(expected));
    }

    #[test]
    fn other_formats_are_left_alone() {
        let good = lock(&[("app", "0.1.0", &[])]);
        for bad in [good.replace("version = 4", "version = 2"), good.clone() + "\n[metadata]\nx = \"1\"\n", "x".into()]
        {
            assert_eq!(merged([&good, &bad, &good]), Err(UNREADABLE.into()), "{bad}");
        }
    }
}

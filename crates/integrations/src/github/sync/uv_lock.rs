//! `uv.lock`. Packages keep the text uv wrote for them.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use carrier_core::Value;

use super::entries::{compare_versions, merge_one, settle};
use super::lock::{undecided, Links, UNREADABLE};
use super::{text, toml};
use crate::shared::json::items;

const PACKAGE: &str = "[[package]]\n";
/// Lists of dependencies by extra or group.
const GROUPED: [&str; 2] = ["optional-dependencies", "dev-dependencies"];

#[derive(Debug, Clone)]
struct Package {
    text: String,
    value: Value,
}

impl PartialEq for Package {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Package {
    fn parse(text: &str) -> Option<Self> {
        let mut document = toml::parse(text)?;
        let value = document["package"].as_array_mut()?.pop()?;
        Some(Self { text: text.trim_end().to_owned(), value })
    }

    fn name(&self) -> &str {
        self.value["name"].as_str().unwrap_or_default()
    }

    fn version(&self) -> &str {
        self.value["version"].as_str().unwrap_or_default()
    }

    /// Part of the project, not downloaded.
    fn is_local(&self) -> bool {
        ["editable", "virtual", "directory"].iter().any(|kind| self.value["source"][*kind].is_string())
    }

    fn id(&self) -> String {
        if self.is_local() {
            return self.name().to_owned();
        }
        format!("{} {} ({})", self.name(), self.version(), self.value["source"])
    }

    fn dependencies(&self) -> impl Iterator<Item = &Value> {
        let grouped = GROUPED.into_iter().filter_map(|key| self.value[key].as_object());
        let grouped = grouped.flat_map(|groups| groups.values().flat_map(items));
        items(&self.value["dependencies"]).iter().chain(grouped)
    }

    /// What the project asks of a package, which only its own entry says.
    fn requirement(&self, name: &str) -> String {
        let metadata = &self.value["metadata"];
        let groups = metadata["requires-dev"].as_object().into_iter().flat_map(|groups| groups.values());
        let all = items(&metadata["requires-dist"]).iter().chain(groups.flat_map(items));
        all.filter(|asked| asked["name"] == name).map(Value::to_string).collect::<Vec<_>>().join(" ")
    }

    /// Whether a list names the same thing twice.
    fn repeats_itself(&self) -> bool {
        let metadata = &self.value["metadata"];
        let grouped = [&self.value[GROUPED[0]], &self.value[GROUPED[1]], &metadata["requires-dev"]];
        let grouped = grouped.into_iter().filter_map(Value::as_object).flat_map(|groups| groups.values());
        let mut lists = [&self.value["dependencies"], &metadata["requires-dist"]].into_iter().chain(grouped);
        lists.any(|list| {
            let mut seen = BTreeSet::new();
            let same = |entry: &Value| format!("{} {} {}", entry["name"], entry["marker"], entry["version"]);
            items(list).iter().any(|entry| !seen.insert(same(entry)))
        })
    }
}

/// Packages by name. There are several of a name when the project resolves
/// differently per platform or Python version.
struct Lock<'a> {
    header: &'a str,
    packages: BTreeMap<String, Vec<Package>>,
}

impl<'a> Lock<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let header = &text[..text.find(PACKAGE)?];
        if toml::parse(header)?["version"] != 1 {
            return None;
        }
        let mut packages = BTreeMap::<String, Vec<Package>>::new();
        for block in text[header.len()..].split(PACKAGE).skip(1) {
            let package = Package::parse(&format!("{PACKAGE}{block}"))?;
            packages.entry(package.name().to_owned()).or_default().push(package);
        }
        let lock = Self { header, packages };
        (lock.render() == text).then_some(lock)
    }

    fn render(&self) -> String {
        let packages: Vec<&str> = self.packages.values().flatten().map(|package| package.text.as_str()).collect();
        format!("{}{}\n", self.header, packages.join("\n\n"))
    }

    /// `None` when a dependency is missing or could be several packages.
    fn links(&self) -> Option<Links> {
        let mut links = Links::default();
        for package in self.packages.values().flatten() {
            for needed in package.dependencies() {
                let name = needed["name"].as_str()?;
                let fits = |p: &&Package| needed["version"].as_str().is_none_or(|version| version == p.version());
                let mut fitting = self.packages.get(name)?.iter().filter(fits);
                let used = fitting.next()?;
                if fitting.next().is_some() && needed["source"].is_null() {
                    return None;
                }
                let asked = if package.is_local() { package.requirement(name) } else { String::new() };
                links.pairs.insert((package.id(), format!("{} {asked}", used.id()).trim_end().to_owned()));
                links.needs.entry(package.id()).or_default().insert(used.id());
            }
        }
        Some(links)
    }
}

fn both_changed(base: Option<Vec<Package>>, ours: Vec<Package>, theirs: Vec<Package>) -> Result<Vec<Package>, ()> {
    let base = base.ok_or(())?;
    let ([base], [our], [their]) = (&base[..], &ours[..], &theirs[..]) else { return Err(()) };
    if our.value["source"] != their.value["source"] {
        return Err(());
    }
    if our.is_local() {
        let merged = text::merge([&base.text, &our.text, &their.text].map(|t| t.as_str()), &settle).ok_or(())?;
        let merged = Package::parse(&merged).filter(|package| !package.repeats_itself()).ok_or(())?;
        return Ok(vec![merged]);
    }
    let extras = |package: &Package| {
        package.value[GROUPED[0]].as_object().map(|extras| extras.keys().cloned().collect::<BTreeSet<_>>())
    };
    let updated_twice = our.version() != base.version() && their.version() != base.version();
    let newer = compare_versions(our.version(), their.version()) == Some(Ordering::Greater);
    (updated_twice && newer && extras(our) == extras(their)).then_some(ours.clone()).ok_or(())
}

pub(super) fn merge(texts: [&str; 3]) -> Result<String, String> {
    let [Some(base), Some(ours), Some(theirs)] = texts.map(Lock::parse) else { return Err(UNREADABLE.into()) };
    if ours.header != theirs.header {
        return Err("the two sides were resolved with different settings or versions of uv".into());
    }
    let names: BTreeSet<&String> = ours.packages.keys().chain(theirs.packages.keys()).collect();
    let mut merged = Lock { header: ours.header, packages: BTreeMap::new() };
    for name in names {
        let of = |side: &Lock<'_>| side.packages.get(name).cloned();
        let package = merge_one(of(&base), of(&ours), of(&theirs), both_changed).map_err(|()| undecided(name))?;
        merged.packages.extend(package.map(|package| (name.clone(), package)));
    }
    let incomplete = || "a package one side removed is needed by the other".to_owned();
    let links = merged.links().ok_or_else(incomplete)?;
    let own = merged.packages.values().flatten().filter(|package| package.is_local()).map(Package::id);
    let needed = links.reachable(own);
    merged.packages.values_mut().for_each(|packages| packages.retain(|package| needed.contains(&package.id())));
    let [links, ours, theirs] = [merged.links(), ours.links(), theirs.links()].map(Option::unwrap_or_default);
    Links::verify(&links, &ours, &theirs)?;
    Ok(merged.render())
}

#[cfg(test)]
pub(in crate::github) mod tests {
    use super::*;

    /// `(name, specifier, version, dependencies)` of what the project needs.
    pub fn lock(packages: &[(&str, &str, &str, &[&str])]) -> String {
        let list = |lines: Vec<String>| format!("[\n{}]\n", lines.concat());
        let named = |name: &str| format!("    {{ name = \"{name}\" }},\n");
        let direct = || packages.iter().filter(|p| !p.1.is_empty());
        let app = format!(
            "[[package]]\nname = \"app\"\nversion = \"1.0\"\nsource = {{ editable = \".\" }}\ndependencies = {}\n\
             [package.metadata]\nrequires-dist = {}",
            list(direct().map(|p| named(p.0)).collect()),
            list(direct().map(|p| format!("    {{ name = \"{}\", specifier = \"{}\" }},\n", p.0, p.1)).collect()),
        );
        let block = |(name, _, version, dependencies): &(&str, &str, &str, &[&str])| {
            let needs = if dependencies.is_empty() {
                String::new()
            } else {
                format!("dependencies = {}", list(dependencies.iter().map(|d| named(d)).collect()))
            };
            format!(
                "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = {{ registry = \
                 \"https://pypi.org/simple\" }}\n{needs}wheels = [\n    {{ url = \"https://f/{name}-{version}.whl\" \
                 }},\n]\n"
            )
        };
        let blocks: Vec<String> = [app].into_iter().chain(packages.iter().map(block)).collect();
        format!("version = 1\nrevision = 3\nrequires-python = \"==3.12.*\"\n\n{}", blocks.join("\n"))
    }

    fn merged(texts: [&String; 3]) -> Result<String, String> {
        merge(texts.map(String::as_str))
    }

    #[test]
    fn a_real_lock_file_is_understood() {
        // carrier's own when it was a Python program. Not named `uv.lock`, or
        // osv-scanner would report its packages.
        let text = include_str!("fixtures/uv.lock.txt").replace("\r\n", "\n");
        assert_eq!(merge([&text, &text, &text]).as_deref(), Ok(text.as_str()));
        let lock = Lock::parse(&text).unwrap();
        assert!(lock.links().unwrap().pairs.len() > 100);
    }

    #[test]
    fn updates_of_neighbours_are_combined() {
        let with = |httpx: [&'static str; 2], uvicorn: [&'static str; 2]| {
            lock(&[("httpx", httpx[0], httpx[1], &[]), ("uvicorn", uvicorn[0], uvicorn[1], &[])])
        };
        let (old, new) = ([">=0.28", "0.28.0"], [">=0.29", "0.29.0"]);
        assert_eq!(merged([&with(old, old), &with(new, old), &with(old, new)]), Ok(with(new, new)));
    }

    #[test]
    fn combinations_nobody_resolved_are_reported() {
        let with = |httpx: [&'static str; 2], client: &'static str| {
            lock(&[("client", ">=1", client, &["httpx"]), ("httpx", httpx[0], httpx[1], &[])])
        };
        let (old, new) = ([">=0.28", "0.28.0"], [">=0.28", "0.29.0"]);
        let error = merged([&with(old, "1.0"), &with(new, "1.0"), &with(old, "1.1")]).unwrap_err();
        assert!(error.contains("'client 1.1"), "{error}");
        // The base branch now forbids the version the pull request brings.
        let capped = [">=0.28,<0.29", "0.28.0"];
        assert!(merged([&with(old, "1.0"), &with(new, "1.0"), &with(capped, "1.0")]).is_err());
    }

    #[test]
    fn a_package_updated_twice_and_other_settings() {
        let at = |version: &'static str| lock(&[("httpx", ">=0.28", version, &[])]);
        assert_eq!(merged([&at("0.28.0"), &at("0.29.0"), &at("0.28.1")]), Ok(at("0.29.0")));
        assert_eq!(merged([&at("0.28.0"), &at("0.28.1"), &at("0.29.0")]), Err(undecided("httpx")));
        let newer_uv = at("0.28.1").replace("revision = 3", "revision = 4");
        assert!(merged([&at("0.28.0"), &at("0.29.0"), &newer_uv]).unwrap_err().contains("versions of uv"));
    }

    #[test]
    fn what_nothing_needs_any_more_is_dropped() {
        let with = |b: (&'static str, &'static [&'static str]), c: (&'static str, &'static [&'static str]), z: bool| {
            let mut packages = vec![("b", ">=1", b.0, b.1), ("c", ">=1", c.0, c.1)];
            packages.extend(z.then_some(("z", "", "1.0", &[][..])));
            lock(&packages)
        };
        let (old, new) = (("1.0", &["z"][..]), ("1.1", &[][..]));
        assert_eq!(
            merged([&with(old, old, true), &with(new, old, true), &with(old, new, true)]),
            Ok(with(new, new, false))
        );
    }
}

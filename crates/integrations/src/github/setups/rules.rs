//! Putting shipped rules into the routing policy without touching the others.

use carrier_core::{Error, Object, Result};

use crate::github::policy::{GitHubPolicy, Rule};

pub(super) fn parse(rules: &[&Object]) -> Result<Vec<Rule>> {
    let rule = |fields: &&Object| {
        serde_json::from_value((*fields).clone().into()).map_err(|e| Error::internal(format!("shipped rule: {e}")))
    };
    rules.iter().map(rule).collect()
}

/// Whether `stored` is the shipped `rule`, whatever people changed about it.
/// Without a mark of its origin it still is when it was only renamed, switched
/// off or limited to other repositories and branches.
fn is_same(stored: &Rule, rule: &Rule) -> bool {
    if !stored.origin.is_empty() {
        return stored.origin == rule.origin;
    }
    let as_stored = Rule {
        name: stored.name.clone(),
        origin: String::new(),
        enabled: stored.enabled,
        repos: stored.repos.clone(),
        branches: stored.branches.clone(),
        ..rule.clone()
    };
    let named = stored.name == rule.name && stored.workflow_id == rule.workflow_id;
    named || as_stored == *stored
}

pub(super) fn are_in(policy: &GitHubPolicy, rules: &[Rule]) -> Result<bool> {
    Ok(rules.iter().all(|rule| policy.rules.iter().any(|stored| is_same(stored, rule))))
}

/// `policy` with `rules` for `repositories`, and the names of those that were
/// added or got more repositories. The rules of others stay before them and so
/// decide first. A shipped rule that is there keeps what people changed; it may
/// have been copied, and then each copy covers its repositories.
pub(super) fn merge(
    mut policy: GitHubPolicy,
    rules: Vec<Rule>,
    repositories: &[String],
) -> Result<(GitHubPolicy, Vec<String>)> {
    let mut changed = Vec::new();
    for rule in rules {
        // Without repositories a rule is for all of them.
        let covered = |name: &&String| policy.rules.iter().any(|stored| is_same(stored, &rule) && stored.is_for(name));
        let missing: Vec<String> = repositories.iter().filter(|name| !covered(name)).cloned().collect();
        if let Some(stored) = policy.rules.iter_mut().find(|stored| is_same(stored, &rule)) {
            stored.origin.clone_from(&rule.origin);
            if !missing.is_empty() {
                stored.repos.extend(missing);
                changed.push(stored.name.clone());
            }
            continue;
        }
        if policy.rules.iter().any(|stored| stored.name == rule.name) {
            return Err(Error::Conflict(format!(
                "there already is a routing rule '{}' that somebody made for something else; rename it, then apply \
                 the setup again",
                rule.name
            )));
        }
        changed.push(rule.name.clone());
        policy.rules.push(Rule { repos: repositories.to_vec(), ..rule });
    }
    Ok((policy, changed))
}

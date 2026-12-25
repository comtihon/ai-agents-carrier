//! Putting shipped rules into the routing policy without touching the others.

use carrier_core::{Error, Object, Result};

use crate::github::policy::{GitHubPolicy, Rule};

pub(super) fn parse(rules: &[&Object]) -> Result<Vec<Rule>> {
    let rule = |fields: &&Object| {
        serde_json::from_value((*fields).clone().into()).map_err(|e| Error::internal(format!("shipped rule: {e}")))
    };
    rules.iter().map(rule).collect()
}

/// Whether `stored` is the shipped `rule`, perhaps renamed, switched off or
/// limited to other repositories and branches.
fn is_same(stored: &Rule, rule: &Rule) -> bool {
    let as_stored = Rule {
        name: stored.name.clone(),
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
/// decide first. A shipped rule that is there keeps what people changed.
pub(super) fn merge(
    mut policy: GitHubPolicy,
    rules: Vec<Rule>,
    repositories: &[String],
) -> Result<(GitHubPolicy, Vec<String>)> {
    let mut changed = Vec::new();
    for rule in rules {
        if let Some(stored) = policy.rules.iter_mut().find(|stored| is_same(stored, &rule)) {
            // Without repositories it is for all of them.
            let missing: Vec<String> =
                if stored.repos.is_empty() { Vec::new() } else { missing_in(stored, repositories) };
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

fn missing_in(rule: &Rule, repositories: &[String]) -> Vec<String> {
    repositories.iter().filter(|name| !rule.is_for(name)).cloned().collect()
}

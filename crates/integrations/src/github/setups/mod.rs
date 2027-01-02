//! What carrier ships for GitHub, and how it is set up.
//!
//! The agents, workflows and rules are data in `packs/github`. Here is what
//! only GitHub knows: whether the prerequisites are met ([`needs`], and
//! [`repository`] for its files), where the rules go ([`rules`]) and what is in
//! the files repositories need ([`files`]), which carrier only ever proposes as
//! a pull request ([`proposal`]).

mod files;
mod forks;
mod needs;
mod proposal;
mod repository;
mod rules;

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::{Object, Result};
use carrier_workflow::packs::setups::{Need, Offer, Proposal, Scope, SetupSupport, Setups};
use carrier_workflow::packs::{IntegrationScopes, Pack, GLOBAL};

use super::settings::GitHub;
use crate::mcp::McpServers;
use crate::shared::settings::Source;
use needs::places;
pub(super) use needs::TOOL_SERVER;
pub(super) use proposal::BRANCH as PROPOSAL_BRANCH;

const WORKFLOWS: [&str; 4] = [
    include_str!("../../../packs/github/review-pull-requests.yaml"),
    include_str!("../../../packs/github/fix-pull-requests.yaml"),
    include_str!("../../../packs/github/update-forks.yaml"),
    include_str!("../../../packs/github/check-fork-update.yaml"),
];
/// What was shipped before under the same names.
const EARLIER: [&str; 12] = [
    include_str!("../../../packs/github/earlier/fix-pull-requests-1.yaml"),
    include_str!("../../../packs/github/earlier/fix-pull-requests-1b.yaml"),
    include_str!("../../../packs/github/earlier/fix-pull-requests-2.yaml"),
    include_str!("../../../packs/github/earlier/fix-pull-requests-3.yaml"),
    include_str!("../../../packs/github/earlier/fix-pull-requests-4.yaml"),
    include_str!("../../../packs/github/earlier/fix-pull-requests-5.yaml"),
    include_str!("../../../packs/github/earlier/fix-pull-requests-6.yaml"),
    include_str!("../../../packs/github/earlier/fix-pull-requests-7.yaml"),
    include_str!("../../../packs/github/earlier/review-pull-requests-1.yaml"),
    include_str!("../../../packs/github/earlier/review-pull-requests-2.yaml"),
    include_str!("../../../packs/github/earlier/review-pull-requests-3.yaml"),
    include_str!("../../../packs/github/earlier/check-fork-update-1.yaml"),
];
/// Setups use the built-in agents instead; installed workflows may still name
/// these.
const AGENTS: [&str; 2] = [
    include_str!("../../../packs/github/agents/github-coder.yaml"),
    include_str!("../../../packs/github/agents/github-reviewer.yaml"),
];
const SETUPS: &str = include_str!("../../../packs/github/setups.yaml");

/// The App for workflow files, as the shipped workflow names it.
const WORKFLOWS_APP: &str = "workflows";

/// The agents and workflows carrier ships for GitHub.
pub fn pack() -> Result<Pack> {
    Pack::embedded("github", &WORKFLOWS, &AGENTS)?.with_earlier(&EARLIER)
}

/// The setups of [`pack`], carried out by `support`.
pub fn offer(pack: &Pack, support: GitHubSetups) -> Result<Offer> {
    Ok(Offer { setups: Setups::parse(SETUPS, pack)?, support: Arc::new(support) })
}

/// See the module.
pub struct GitHubSetups {
    pub github: Arc<GitHub>,
    pub mcp: McpServers,
    /// Whether agents reach tool servers through carrier's credential broker,
    /// which alone can limit what they do there.
    pub broker_enabled: bool,
}

#[async_trait]
impl SetupSupport for GitHubSetups {
    async fn targets(&self) -> Result<Vec<String>> {
        let connected = self.github.installations().await?;
        let usable = connected.into_iter().filter(|i| !i.details.suspended);
        let mut names: Vec<String> = usable.flat_map(|i| i.details.repositories).collect();
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }

    async fn needs(&self, keys: &[&str], scope: &Scope) -> Result<Vec<Need>> {
        self.look(keys, scope).await
    }

    async fn has_rules(&self, rules: &[&Object]) -> Result<bool> {
        rules::are_in(&self.github.policy().await?, &rules::parse(rules)?)
    }

    async fn check_rules(&self, rules: &[&Object], targets: &[String]) -> Result<()> {
        rules::merge(self.github.policy_to_change().await?, rules::parse(rules)?, targets).map(drop)
    }

    async fn install_rules(&self, rules: &[&Object], targets: &[String], actor: Option<&str>) -> Result<Vec<String>> {
        let rules = rules::parse(rules)?;
        self.github.change_policy(actor, |policy| rules::merge(policy, rules.clone(), targets)).await
    }

    async fn propose(&self, keys: &[&str], scope: &Scope) -> Result<Vec<Proposal>> {
        let mut proposals = Vec::new();
        let forks = self.forks_of(keys, scope).await?;
        for place in places(keys, scope, &forks) {
            let proposed = self.propose_in(&place, &scope.options).await;
            proposals.extend(proposed.unwrap_or_else(|error| {
                let detail = format!("carrier could not open a pull request: {error}");
                vec![Proposal { target: place.target.to_owned(), url: None, detail }]
            }));
        }
        Ok(proposals)
    }
}

/// The main App is configured once for the whole carrier. Its steps are built
/// in, so it lists none.
pub struct GitHubScopes(pub Arc<GitHub>);

#[async_trait]
impl IntegrationScopes for GitHubScopes {
    fn name(&self) -> &str {
        "github"
    }

    fn label(&self) -> &str {
        "GitHub"
    }

    fn is_git(&self) -> bool {
        true
    }

    async fn active_scope(&self, _: Option<&str>) -> Result<Option<String>> {
        Ok(self.0.config().await?.map(|_| GLOBAL.to_owned()))
    }

    async fn configured_scope(&self, team_id: Option<&str>) -> Result<Option<String>> {
        match team_id {
            Some(_) => Ok(None),
            None => self.active_scope(None).await,
        }
    }

    async fn all_scopes(&self) -> Result<Vec<String>> {
        Ok(self.active_scope(None).await?.into_iter().collect())
    }

    /// Not when the UI overrides the deployment: there somebody is asked.
    async fn is_deployed(&self) -> Result<bool> {
        Ok(self.0.config().await?.is_some_and(|config| config.source == Source::Env))
    }
}

#[cfg(test)]
mod tests;

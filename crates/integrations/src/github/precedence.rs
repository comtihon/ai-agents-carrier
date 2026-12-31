//! Rules that make room for others (`yields_to`).
//!
//! Looked up for every event instead of being written into the filters of the
//! rule that yields: so it holds whichever of the two was added first, only
//! where the other one works, and ends when that one is switched off or gone.

use carrier_core::{Error, Result};

use super::events::GitHubEvent;
use super::policy::{contains, GitHubPolicy, Rule, RuleAction};
use super::stale::as_event_of;

impl Rule {
    fn yields_to(&self, other: &Self) -> bool {
        self.yields_to.contains(&other.name) || self.yields_to.contains(&other.origin)
    }

    /// Whether the pull request of `event` is this rule's business, whatever
    /// just happened to it and whatever its workflow has marked it with.
    fn is_about(&self, event: &GitHubEvent) -> bool {
        let mut event = as_event_of(self, event);
        event.labels.retain(|label| !contains(&self.exclude_labels, label));
        let of_size =
            self.update_types.is_empty() || event.size_for_rules().is_some_and(|size| self.takes(size, &event));
        self.action == RuleAction::Workflow && event.pr_number.is_some() && of_size && self.could_match(&event)
    }
}

impl GitHubPolicy {
    /// Whether `rule` leaves the pull request of `event` to a rule it yields to.
    pub(super) fn yields(&self, rule: &Rule, event: &GitHubEvent) -> bool {
        !rule.yields_to.is_empty() && self.rules.iter().any(|other| rule.yields_to(other) && other.is_about(event))
    }

    /// Whether `rule` would start its workflow once more for a pull request it
    /// already had a run for.
    pub(super) fn could_restart(&self, rule: &Rule, event: &GitHubEvent) -> bool {
        rule.could_restart(event) && !self.yields(rule, event)
    }

    /// Two rules that yield to each other would leave everything alone. A name
    /// no rule has is fine: the rule may be added later.
    pub(super) fn check_yielding(&self) -> Result<()> {
        for rule in self.rules.iter().filter(|rule| !rule.yields_to.is_empty()) {
            if let Some(other) = self.rules.iter().find(|other| rule.yields_to(other) && !other.yields_to.is_empty()) {
                return Err(Error::Invalid(format!(
                    "rule '{}': yields_to names '{}', which yields to others itself",
                    rule.name, other.name
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "precedence_tests.rs"]
mod tests;

//! Pull requests whose checks are red because their base branch is broken.
//!
//! A new release of a tool can fail every pull request of a repository, also
//! while the last checks of the base branch are green: they ran before. So
//! [`health`] lets GitHub run those again, which costs no agent. If the base is
//! broken, [`fix`] opens one pull request that repairs it, and those that wait
//! for it are remembered in [`notes`]. [`release`], a part of
//! `github.reconcile`, starts the workflow for the repair, and again for each
//! blocked pull request once the base branch works.
//!
//! All of them ask the same two things first: what is known at the [`tip`] of
//! the base branch, and whether the pull request contains it
//! ([`health::Case::standing`]). One that does not is brought up to date before
//! an agent or a person looks at it.
//!
//! Checks that say nothing about any branch, because no step of the project ran,
//! are for [`early`].

mod actions;
mod early;
mod effects;
mod fix;
mod health;
mod notes;
mod release;
#[cfg(test)]
mod tests;
mod tip;

pub(super) use actions::APP as ACTIONS_APP;
pub(super) use fix::{Answer, Blocked};
pub(super) use health::{Look, Patient};
pub(super) use notes::Notes;
pub(super) use release::run;

use super::events::GitHubEvent;

/// Branches of carrier's own that repair a base branch begin with this. The
/// merge workflow in `packs/github/repository` names it, too.
pub(super) const BRANCH: &str = "carrier/fix-base-";
/// Of a pull request that waits for such a repair: nobody has to do anything.
const WAITING: &str = "carrier-waiting";
const NEEDS_HUMAN: &str = "carrier-needs-human";

/// Whether the event is about a pull request that repairs a base branch. No
/// routing rule is: `github.reconcile` starts its runs. `bot` is carrier's own
/// login: others could keep their pull requests away from the rules.
pub(super) fn is_base_fix(event: &GitHubEvent, bot: &str) -> bool {
    event.head_branch.starts_with(BRANCH)
        && event.pr_from_fork == Some(false)
        && event.pr_author.eq_ignore_ascii_case(bot)
}

/// The same for an event that lacks what only the pull request says.
pub(super) fn may_be_base_fix(event: &GitHubEvent) -> bool {
    event.pr_number.is_some() && event.head_branch.starts_with(BRANCH)
}

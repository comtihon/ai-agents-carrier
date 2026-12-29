//! Who may answer an approval, among those who see it.
//!
//! A super admin gives each user a level. Without one it is
//! [`ApprovalLevel::All`]: everybody who saw an approval could answer it
//! before there were levels, and nobody loses that by an update. Being named
//! as an approver, of a step or of its whole workflow, counts at every level
//! but [`ApprovalLevel::None`].

use carrier_core::model::{ApprovalLevel, Caller, Ownership};
use carrier_core::{Error, Result};

use crate::visibility::{owns, team_role};

/// The level that applies to `caller`. No person behind it: every approval, as
/// a service passes on the decisions of people.
pub fn level(caller: &Caller) -> ApprovalLevel {
    caller.subject().map_or(ApprovalLevel::All, |subject| subject.approvals)
}

/// Whether an approval of a workflow that belongs to `ownership` (`None`: it
/// is gone) and names `approvers` is the caller's to answer. Whether they see
/// it at all is another question.
pub fn can_approve(caller: &Caller, ownership: Option<&Ownership>, approvers: &[String]) -> bool {
    let Some(subject) = caller.subject() else { return true };
    match subject.approvals {
        ApprovalLevel::All => true,
        ApprovalLevel::Team => {
            ownership.is_some_and(|o| owns(subject, o) || team_role(subject, o).is_some())
                || subject.is_named(approvers)
        }
        ApprovalLevel::Personal => subject.is_named(approvers),
        ApprovalLevel::None => false,
    }
}

/// Refuse a change with which somebody makes themselves an approver although
/// a super admin limited what they may approve.
pub fn check_naming<'a>(
    caller: &Caller,
    before: impl IntoIterator<Item = &'a String>,
    after: impl IntoIterator<Item = &'a String>,
) -> Result<()> {
    let Some(subject) = caller.subject().filter(|s| s.approvals != ApprovalLevel::All) else { return Ok(()) };
    let named = |names: Vec<String>| subject.is_named(&names);
    if named(after.into_iter().cloned().collect()) && !named(before.into_iter().cloned().collect()) {
        return Err(Error::Forbidden("You cannot name yourself as an approver; ask somebody else to".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use carrier_core::model::{Subject, TeamRole, Visibility};

    use super::*;
    use crate::testing::subject;

    #[test]
    fn each_level_covers_what_it_says() {
        let owned = |owner: &str, team: Option<&str>| Ownership {
            owner_id: Some(owner.into()),
            visibility: if team.is_some() { Visibility::Team } else { Visibility::Public },
            team_id: team.map(str::to_owned),
            ..Ownership::default()
        };
        let named = vec!["ANN@example.com ".to_owned()];
        let (public, teams, own) = (owned("bob", None), owned("bob", Some("t")), owned("ann", None));
        // Public, of the team, own, named, of a deleted workflow.
        let cases = [
            (ApprovalLevel::All, [true, true, true, true, true]),
            (ApprovalLevel::Team, [false, true, true, true, false]),
            (ApprovalLevel::Personal, [false, false, false, true, false]),
            (ApprovalLevel::None, [false; 5]),
        ];
        for (approvals, expected) in cases {
            let ann = Subject {
                email: Some("ann@example.com".into()),
                team: Some(("t".into(), TeamRole::Member)),
                approvals,
                ..subject("ann")
            };
            let ann = Caller::User { subject: ann, permissions: Default::default() };
            let found = [
                can_approve(&ann, Some(&public), &[]),
                can_approve(&ann, Some(&teams), &[]),
                can_approve(&ann, Some(&own), &[]),
                can_approve(&ann, Some(&public), &named),
                can_approve(&ann, None, &[]),
            ];
            assert_eq!(found, expected, "{approvals:?}");
            assert_eq!(check_naming(&ann, [], &named).is_ok(), approvals == ApprovalLevel::All);
            assert!(check_naming(&ann, &named, &named).is_ok());
        }
        assert!(can_approve(&Caller::System, None, &[]));
    }
}

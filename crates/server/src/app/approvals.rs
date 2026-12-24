use carrier_core::model::Caller;
use carrier_steps::approvals::Reviewer;

/// Who a decision is attributed to. Empty with authentication off: there is
/// nobody to name.
pub fn reviewer(caller: &Caller) -> Reviewer {
    let Some(subject) = caller.subject() else { return Reviewer::default() };
    let name = subject.name.as_ref().or(subject.email.as_ref()).unwrap_or(&subject.id);
    Reviewer { name: name.clone(), id: subject.id.clone(), ..Reviewer::default() }
}

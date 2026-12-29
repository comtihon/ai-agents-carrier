use crate::model::{Caller, WorkflowDefinition};

/// Who may see and manage what, decided by the authorization layer.
/// Permissions ([`Caller::require`]) are checked separately.
pub trait AccessPolicy: Send + Sync {
    /// Whether `caller` may know that `workflow` exists; its runs follow it.
    /// Workflows of an integration are seen by its administrators only.
    fn can_see(&self, caller: &Caller, workflow: &WorkflowDefinition) -> bool;

    /// Whether an approval of `workflow` (`None`: it is gone) that names
    /// `approvers` is `caller`'s to answer, given that they see it.
    fn can_approve(&self, caller: &Caller, workflow: Option<&WorkflowDefinition>, approvers: &[String]) -> bool {
        let _ = (caller, workflow, approvers);
        true
    }

    /// Whether `caller` may configure `integration` (`system` = carrier's own
    /// housekeeping) and therefore its workflows.
    fn can_manage_integration(&self, caller: &Caller, integration: &str) -> bool;
}

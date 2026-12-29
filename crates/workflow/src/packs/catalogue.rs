//! Which step types a caller may use, and what using an integration's means.

use carrier_core::model::{Caller, Visibility, WorkflowDefinition};
use carrier_core::step::StepTypeInfo;
use carrier_core::{json, Error, Object, Result};

use super::{Integration, IntegrationWorkflows};
use crate::definition::normalize::normalized;

fn team_of(caller: &Caller) -> Option<&str> {
    Some(caller.subject()?.team.as_ref()?.0.as_str())
}

fn row(info: &StepTypeInfo) -> Object {
    Object::from_iter([
        ("type".to_owned(), json!(info.name)),
        ("label".to_owned(), json!(info.label)),
        ("trigger".to_owned(), json!(info.trigger)),
        ("integration".to_owned(), json!(info.integration)),
    ])
}

impl IntegrationWorkflows {
    /// The step types `caller` may use: the general ones, and those of an
    /// integration they manage while it is active for their team.
    pub async fn step_catalogue(&self, caller: &Caller) -> Vec<Object> {
        let all = self.deps.registry.catalogue();
        let owner = |info: &StepTypeInfo| self.integrations.iter().find(|i| i.scopes.step_types().contains(&info.name));
        let mut rows: Vec<Object> = all.iter().filter(|info| owner(info).is_none()).map(row).collect();
        for Integration { scopes, .. } in &self.integrations {
            let own: Vec<&StepTypeInfo> = all.iter().filter(|i| scopes.step_types().contains(&i.name)).collect();
            if own.is_empty() || !self.deps.access.can_manage_integration(caller, scopes.name()) {
                continue;
            }
            let scope = scopes.active_scope(team_of(caller)).await.unwrap_or_else(|error| {
                tracing::warn!(integration = scopes.name(), %error, "integration state is unknown; its steps are hidden");
                None
            });
            let Some(scope) = scope else { continue };
            rows.extend(own.into_iter().map(|info| {
                let mut entry = row(info);
                entry.extend(scopes.step_details(info.name));
                entry.insert("integration".into(), scopes.name().into());
                entry.insert("scope".into(), scope.clone().into());
                entry
            }));
        }
        rows
    }

    /// Check that `caller` may save `workflow` with the integration steps it
    /// has, and stamp the integration on it, which limits who sees it.
    /// `previous` is the stored version: while its steps do not change, an
    /// inactive integration is no reason to refuse.
    pub async fn stamp(
        &self,
        caller: &Caller,
        workflow: &mut WorkflowDefinition,
        previous: Option<&WorkflowDefinition>,
    ) -> Result<()> {
        let registry = &self.deps.registry;
        let uses = |i: &&Integration| {
            let own = i.scopes.step_types();
            registry.uses_any_of(&workflow.steps, own) || registry.uses_any_of(&workflow.on_finish, own)
        };
        let Some(Integration { scopes, .. }) = self.integrations.iter().find(uses) else {
            // A workflow of an integration stays one, whatever steps are left.
            workflow.integration = previous.and_then(|p| p.integration.clone());
            return Ok(());
        };
        let label = scopes.label();
        if !self.deps.access.can_manage_integration(caller, scopes.name()) {
            return Err(Error::Forbidden(format!(
                "{label} steps can only be saved by someone who may modify the {label} integration (super admin): \
                 workflows using them are integration workflows"
            )));
        }
        let unchanged = previous.is_some_and(|p| normalized(&p.steps) == normalized(&workflow.steps));
        let team = match workflow.ownership.visibility {
            Visibility::Team => workflow.ownership.team_id.as_deref().or(team_of(caller)),
            Visibility::Public | Visibility::Private => None,
        };
        if !unchanged && scopes.active_scope(team).await?.is_none() {
            let place = team.map_or("this carrier".to_owned(), |id| format!("team {id}"));
            return Err(Error::Invalid(format!(
                "the {label} integration is not active for {place}: configure it (Integrations → {label}) before saving \
                 a workflow with {label} steps ({})",
                scopes.step_types().join(", ")
            )));
        }
        workflow.integration = Some(scopes.name().to_owned());
        Ok(())
    }
}

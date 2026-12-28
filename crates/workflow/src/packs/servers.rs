//! Default workflows of which there is one for all scopes on a server.

use carrier_core::model::WorkflowDefinition;
use carrier_core::Result;

use super::{ours, workflow_id, IntegrationScopes, IntegrationWorkflows, Marks, Pack, PackWorkflow};

/// Where the one copy of such a workflow is, or belongs.
pub(super) struct Home {
    pub scope: String,
    pub stored: Option<WorkflowDefinition>,
    /// Copies in other scopes, from versions that had one in each. They are
    /// left to their administrators.
    pub duplicates: Vec<String>,
}

/// `scope` and all others on its server, in the order of all scopes.
pub(super) async fn beside(scopes: &dyn IntegrationScopes, scope: &str) -> Result<Vec<String>> {
    let server = scopes.server_of(scope).await?;
    let mut found = Vec::new();
    for other in scopes.all_scopes().await? {
        if other == scope || (server.is_some() && scopes.server_of(&other).await? == server) {
            found.push(other);
        }
    }
    Ok(found)
}

impl IntegrationWorkflows {
    /// The copy that is on, else any copy, else where the workflow it was split
    /// from is on, else `fallback`.
    pub(super) async fn home(
        &self,
        pack: &Pack,
        workflow: &PackWorkflow,
        beside: &[String],
        fallback: &str,
    ) -> Result<Home> {
        let (mut copies, mut was_on) = (Vec::new(), None);
        for scope in beside {
            if let Some(stored) = self.stored(pack, &workflow.default_key, scope).await? {
                copies.push((scope.clone(), stored));
            }
            if was_on.is_none() && self.is_split_from_running(pack, workflow, scope).await? {
                was_on = Some(scope.clone());
            }
        }
        let chosen = copies.iter().position(|(_, stored)| stored.enabled).unwrap_or(0);
        let (scope, stored) = match (chosen < copies.len()).then(|| copies.remove(chosen)) {
            Some((scope, stored)) => (scope, Some(stored)),
            None => (was_on.unwrap_or_else(|| fallback.to_owned()), None),
        };
        Ok(Home { scope, stored, duplicates: copies.into_iter().map(|(_, copy)| copy.id).collect() })
    }

    /// Whether an earlier version of the workflow it was split from is on in
    /// `scope`: that one still does this work.
    pub(super) async fn is_split_from_running(
        &self,
        pack: &Pack,
        workflow: &PackWorkflow,
        scope: &str,
    ) -> Result<bool> {
        let Some(origin) = workflow.split_from.as_ref().and_then(|key| pack.workflow(key)) else { return Ok(false) };
        let stored = self.stored(pack, &origin.default_key, scope).await?;
        Ok(stored.is_some_and(|s| s.enabled && s.pack_version.as_ref() != Some(&origin.pack_version)))
    }

    async fn stored(&self, pack: &Pack, key: &str, scope: &str) -> Result<Option<WorkflowDefinition>> {
        let stored = self.deps.workflows.get(&workflow_id(&pack.integration, key, scope)).await?;
        Ok(stored.filter(|stored| ours(pack, key, stored)))
    }

    /// Whether `workflow` is to be created in `scope`: once per server, also
    /// when it was deleted since.
    pub(super) async fn belongs_in(
        &self,
        scopes: &dyn IntegrationScopes,
        marks: &Marks,
        pack: &Pack,
        workflow: &PackWorkflow,
        scope: &str,
    ) -> Result<bool> {
        if !workflow.per_server {
            return Ok(true);
        }
        let beside = beside(scopes, scope).await?;
        for other in beside.iter().filter(|other| *other != scope) {
            if self.is_marked(marks, pack, workflow, other).await? {
                return Ok(false);
            }
        }
        let first = beside.first().map_or(scope, String::as_str);
        Ok(self.home(pack, workflow, &beside, first).await?.scope == scope)
    }
}

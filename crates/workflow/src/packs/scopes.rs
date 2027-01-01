use async_trait::async_trait;
use carrier_core::{Object, Result};

/// The scope of an integration configured for the whole carrier; any other
/// scope is a team id.
pub const GLOBAL: &str = "global";

/// What an integration contributes to workflows, and where it is configured.
#[async_trait]
pub trait IntegrationScopes: Send + Sync {
    fn name(&self) -> &str;
    /// For messages: `Sentry`.
    fn label(&self) -> &str;

    /// Whether agents reach git repositories through it.
    fn is_git(&self) -> bool {
        false
    }

    /// Step types only this integration provides. They are offered, and a
    /// workflow using them can be saved, only while the integration is active
    /// and by whoever may manage it.
    fn step_types(&self) -> &'static [&'static str] {
        &[]
    }

    /// More about one of [`Self::step_types`] for the catalogue
    /// (`description`, `fields`).
    fn step_details(&self, step_type: &str) -> Object {
        let _ = step_type;
        Object::new()
    }

    /// Whose configuration a workflow of `team_id` uses: the team's own, else
    /// the global one; `None` = the integration is not active for it.
    async fn active_scope(&self, team_id: Option<&str>) -> Result<Option<String>>;

    /// The scope `team_id` names (`None` = global) if it is configured there.
    async fn configured_scope(&self, team_id: Option<&str>) -> Result<Option<String>>;

    async fn all_scopes(&self) -> Result<Vec<String>>;

    /// What `scope` shares with other scopes: of a default workflow that is
    /// [`super::PackWorkflow::per_server`] there is one for all scopes with the
    /// same server. `None`: it shares nothing.
    async fn server_of(&self, scope: &str) -> Result<Option<String>> {
        let _ = scope;
        Ok(None)
    }

    /// Called before default workflows are created: decide what depends on
    /// which workflows were there before.
    async fn prepare(&self) -> Result<()> {
        Ok(())
    }

    /// Whether what is in effect for the whole carrier was configured by the
    /// deployment. Nobody was asked then what of a pack that is installed on
    /// request they want, so its workflows are created switched off.
    async fn is_deployed(&self) -> Result<bool> {
        Ok(false)
    }

    /// Follows "not configured for team <id>" with what to do instead.
    fn team_hint(&self) -> String {
        format!("{} is configured for the whole carrier: omit team_id", self.label())
    }
}

//! Who sees a definition.

use carrier_auth::access::{ScopeRequest, Scoped};
use carrier_auth::visibility::team_of;
use carrier_core::model::{AgentDefinition, Owned, Ownership, Permission, Visibility, WorkflowDefinition};
use serde::Deserialize;

use crate::routes::managed;

use super::tool::{say, Ctx, Outcome, Tool};
use super::{people, resolve, sources};

pub fn tools() -> Vec<Tool> {
    vec![Tool::new("set_resource_visibility", Permission::Write, set)]
}

#[derive(Deserialize)]
struct Set {
    kind: String,
    resource: String,
    visibility: String,
    team: String,
}

type Scopes = [Ownership; 2];

fn scopes<T: Owned>(before: &T, saved: &T) -> Scopes {
    [before.ownership().clone(), saved.ownership().clone()]
}

async fn share_workflow(ctx: &Ctx, item: &WorkflowDefinition, scope: &ScopeRequest) -> Outcome<Scopes> {
    if item.readonly {
        return say(format!("Workflow '{}' is read-only and cannot be modified.", item.id));
    }
    let app = &ctx.app;
    let changed = |stored: WorkflowDefinition| async move {
        let mut workflow = stored.clone();
        // The integration of the workflow has to be active where it will be.
        workflow.ownership.visibility = scope.visibility.unwrap_or(stored.ownership.visibility);
        workflow.ownership.team_id = scope.team_id.clone().or(workflow.ownership.team_id);
        app.integrations.stamp(&ctx.caller, &mut workflow, Some(&stored)).await?;
        Ok(workflow)
    };
    let saved = managed::edit(&app.managed, &app.workflows, &ctx.caller, &item.id, scope, changed).await?;
    app.scheduler.workflows_changed();
    Ok(scopes(item, &saved))
}

async fn share_agent(ctx: &Ctx, item: &AgentDefinition, scope: &ScopeRequest) -> Outcome<Scopes> {
    if item.builtin() {
        return say(format!(
            "Agent '{}' is built into carrier and cannot be changed; create your own agent instead.",
            item.id
        ));
    }
    let app = &ctx.app;
    let unchanged = |stored: AgentDefinition| std::future::ready(Ok(stored));
    let saved = managed::edit(&app.managed, &app.agents, &ctx.caller, &item.id, scope, unchanged).await?;
    Ok(scopes(item, &saved))
}

/// For kinds nothing but their owner has a say in.
async fn share<T: Owned>(ctx: &Ctx, of: &Scoped<T>, item: &T, scope: &ScopeRequest) -> Outcome<Scopes> {
    let saved = of.edit(&ctx.caller, item.id(), scope, |stored| std::future::ready(Ok(stored))).await?;
    Ok(scopes(item, &saved))
}

async fn set(ctx: Ctx, args: Set) -> Outcome {
    let kind = args.kind.trim().to_lowercase().replace([' ', '_'], "");
    let kind = kind.strip_suffix('s').unwrap_or(&kind);
    if !["workflow", "agent", "datasource", "script"].contains(&kind) {
        return say(format!(
            "Unknown kind '{kind}'; expected workflow, agent, datasource or script (events have no owner or \
             visibility of their own)."
        ));
    }
    let visibility = match args.visibility.trim().to_lowercase().as_str() {
        "public" => Visibility::Public,
        "team" => Visibility::Team,
        "private" => Visibility::Private,
        other => return say(format!("Unknown visibility '{other}'; expected one of: public, team, private.")),
    };
    let mut scope = ScopeRequest { visibility: Some(visibility), team_id: None };
    if !args.team.trim().is_empty() {
        if visibility != Visibility::Team {
            return say("A team can only be given with visibility 'team'.");
        }
        scope.team_id = Some(people::team(&ctx, &args.team).await?.id);
    }
    let app = &ctx.app;
    let (label, id, [before, after]) = match kind {
        "workflow" => {
            let item = resolve::workflow(&ctx, &args.resource).await?;
            ("Workflow", item.id.clone(), share_workflow(&ctx, &item, &scope).await?)
        }
        "agent" => {
            let item = resolve::agent(&ctx, &args.resource).await?;
            ("Agent", item.id.clone(), share_agent(&ctx, &item, &scope).await?)
        }
        "script" => {
            let item = resolve::script(&ctx, &args.resource).await?;
            ("Script", item.id.clone(), share(&ctx, &app.scripts, &item, &scope).await?)
        }
        _ => {
            let item = sources::resolve(&ctx, &args.resource).await?;
            ("Data source", item.id.clone(), share(&ctx, app.sources.scoped(), &item, &scope).await?)
        }
    };
    let names = app.directory.team_names().await?;
    let describe = |own: &Ownership| match own.visibility {
        Visibility::Public => "public".to_owned(),
        Visibility::Private => "private".to_owned(),
        Visibility::Team => {
            let id = team_of(own).unwrap_or_default();
            format!("team (team '{}')", names.get(id).map_or(id, String::as_str))
        }
    };
    let owner = after.owner_name.as_deref().or(after.owner_id.as_deref()).unwrap_or("nobody");
    let now = describe(&after);
    if (before.visibility, team_of(&before)) == (after.visibility, team_of(&after)) {
        return Ok(format!("{label} '{id}' is already {now}; nothing changed. Owner: {owner}."));
    }
    Ok(format!("{label} '{id}' is now {now} (was: {}). Owner: {owner}.", describe(&before)))
}

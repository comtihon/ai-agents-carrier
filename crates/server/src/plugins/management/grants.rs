//! Access to a definition for a person or a workflow its visibility leaves
//! out.

use carrier_auth::access::{GrantRequest, Scoped};
use carrier_core::model::{Grant, GrantAccess, GranteeType, Owned, Permission};
use serde::Deserialize;

use super::people::one_user;
use super::resolve::{search, Found};
use super::tool::{say, Ctx, Outcome, Tool};
use super::{resolve, sources};
use crate::app::Services;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("list_resource_grants", Permission::Read, list),
        Tool::new("grant_resource_access", Permission::Write, grant),
        Tool::new("revoke_resource_access", Permission::Delete, revoke),
    ]
}

/// A definition something can be granted on.
enum Target {
    Datasource(String),
    Agent(String),
    Workflow(String),
}

/// Run `$body` with `$of`, the definitions of the target's kind, and `$id`.
macro_rules! on {
    ($target:expr, $app:expr, |$of:ident, $id:ident| $body:expr) => {{
        let app: &Services = $app;
        match $target {
            Target::Datasource($id) => {
                let $of = app.sources.scoped();
                $body
            }
            Target::Agent($id) => {
                let $of = &app.agents;
                $body
            }
            Target::Workflow($id) => {
                let $of = &app.workflows;
                $body
            }
        }
    }};
}

impl Target {
    async fn find(ctx: &Ctx, kind: &str, resource: &str) -> Outcome<Self> {
        Ok(match kind.trim().to_lowercase().as_str() {
            "datasource" | "datasources" | "data source" | "data_source" => {
                Self::Datasource(sources::resolve(ctx, resource).await?.id)
            }
            "agent" | "agents" => Self::Agent(resolve::agent(ctx, resource).await?.id),
            "workflow" | "workflows" => Self::Workflow(resolve::workflow(ctx, resource).await?.id),
            _ => return say(format!("Unknown kind '{kind}'; grants exist for datasource, agent and workflow.")),
        })
    }

    /// `agent 'reviewer'`.
    fn label(&self) -> String {
        match self {
            Self::Datasource(id) => format!("datasource '{id}'"),
            Self::Agent(id) => format!("agent '{id}'"),
            Self::Workflow(id) => format!("workflow '{id}'"),
        }
    }

    async fn grants(&self, ctx: &Ctx) -> Outcome<Vec<Grant>> {
        Ok(on!(self, &ctx.app, |of, id| of.grants(&ctx.caller, id).await)?)
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

fn level(access: GrantAccess) -> &'static str {
    match access {
        GrantAccess::Read => "read",
        GrantAccess::ReadWrite => "read & write",
    }
}

fn kind_of(grantee: GranteeType) -> &'static str {
    match grantee {
        GranteeType::User => "user",
        GranteeType::Workflow => "workflow",
    }
}

fn who(grant: &Grant) -> &str {
    grant.grantee_name.as_deref().filter(|name| !name.is_empty()).unwrap_or(&grant.grantee_id)
}

fn parse_type(text: &str) -> Outcome<GranteeType> {
    match text.trim().to_lowercase().as_str() {
        "" | "user" => Ok(GranteeType::User),
        "workflow" => Ok(GranteeType::Workflow),
        _ => say(format!("Unknown grantee_type '{text}'; expected user or workflow.")),
    }
}

/// The id of a grantee. Users are looked up among everyone, not only one's
/// team; a workflow the caller cannot see is taken by its id.
async fn grantee(ctx: &Ctx, of: GranteeType, query: &str) -> Outcome<String> {
    let query = query.trim();
    if query.is_empty() {
        return say(format!("Say which {} to grant access to.", kind_of(of)));
    }
    if of == GranteeType::Workflow {
        let visible = ctx.app.workflows.list(&ctx.caller).await?;
        return Ok(match search(visible, query, |w| (&w.id, &w.name)) {
            Found::One(workflow) => workflow.id,
            _ => query.to_owned(),
        });
    }
    if let Some(user) = ctx.app.directory.user(query).await? {
        return Ok(user.sub);
    }
    let unknown = format!("User '{query}' not found. A user is known to carrier only after their first sign-in.");
    // As carrier: whom something can be shared with is not limited to those
    // the caller administers.
    let everyone = ctx.app.teams.users(&carrier_core::model::Caller::System).await?;
    Ok(one_user(everyone, query, &unknown)?.sub)
}

#[derive(Deserialize)]
struct List {
    kind: String,
    resource: String,
}

fn line(grant: &Grant) -> String {
    let id = if who(grant) == grant.grantee_id { String::new() } else { format!(" (id: {})", grant.grantee_id) };
    let by = grant.granted_by_name.as_ref().map(|name| format!(", granted by {name}")).unwrap_or_default();
    format!(
        "- {} {}{id}: {}{by} [grant id: {}]",
        kind_of(grant.grantee_type),
        who(grant),
        level(grant.access),
        grant.id
    )
}

async fn list(ctx: Ctx, args: List) -> Outcome {
    let target = Target::find(&ctx, &args.kind, &args.resource).await?;
    let grants = target.grants(&ctx).await?;
    if grants.is_empty() {
        return say(format!("{} is not shared beyond its visibility.", capitalized(&target.label())));
    }
    let lines: Vec<String> = grants.iter().map(line).collect();
    Ok(format!("Grants on {}:\n{}", target.label(), lines.join("\n")))
}

#[derive(Deserialize)]
struct Give {
    kind: String,
    resource: String,
    grantee: String,
    grantee_type: String,
    access: String,
}

async fn give<T: Owned>(
    ctx: &Ctx,
    of: &Scoped<T>,
    id: &str,
    request: &GrantRequest,
) -> Outcome<(Option<Grant>, Grant)> {
    let before = of.find_grant(&ctx.caller, id, request.grantee_type, &request.grantee_id).await?;
    Ok((before, of.grant(&ctx.caller, id, request).await?))
}

async fn grant(ctx: Ctx, args: Give) -> Outcome {
    let grantee_type = parse_type(&args.grantee_type)?;
    let access = match args.access.trim().to_lowercase().replace(['-', ' '], "_").as_str() {
        "" | "read" | "read_only" | "readonly" => GrantAccess::Read,
        "rw" | "write" | "readwrite" | "read_write" => GrantAccess::ReadWrite,
        other => return say(format!("Refused: access '{other}' is unknown; expected read or read_write")),
    };
    let target = Target::find(&ctx, &args.kind, &args.resource).await?;
    let grantee_id = grantee(&ctx, grantee_type, &args.grantee).await?;
    let request = GrantRequest { grantee_type, grantee_id, access };
    let (before, saved) = on!(&target, &ctx.app, |of, id| give(&ctx, of, id, &request).await)?;
    let (now, place) = (level(saved.access), target.label());
    let who = format!("{} {}", kind_of(grantee_type), who(&saved));
    Ok(match before {
        None => format!("Granted {who} {now} access to {place} [grant id: {}].", saved.id),
        Some(before) if before.access == saved.access => {
            format!("{} already had {now} access to {place}; nothing changed.", capitalized(&who))
        }
        Some(before) => format!("Changed {who}'s access to {place} from {} to {now}.", level(before.access)),
    })
}

#[derive(Deserialize)]
struct Revoke {
    kind: String,
    resource: String,
    grantee: String,
    grantee_type: String,
}

async fn revoke(ctx: Ctx, args: Revoke) -> Outcome {
    let grantee_type = parse_type(&args.grantee_type)?;
    let target = Target::find(&ctx, &args.kind, &args.resource).await?;
    let grants = target.grants(&ctx).await?;
    let query = args.grantee.trim();
    let found = match grants.iter().find(|grant| grant.id == query) {
        Some(grant) => Some(grant),
        None => {
            let id = grantee(&ctx, grantee_type, query).await?;
            grants.iter().find(|grant| grant.grantee_type == grantee_type && grant.grantee_id == id)
        }
    };
    let place = target.label();
    let Some(found) = found else {
        let kind = capitalized(kind_of(grantee_type));
        return say(format!("{kind} '{query}' holds no grant on {place}; nothing changed."));
    };
    on!(&target, &ctx.app, |of, id| of.revoke(&ctx.caller, id, &found.id).await)?;
    Ok(format!("Revoked {} {}'s access to {place}.", kind_of(found.grantee_type), who(found)))
}

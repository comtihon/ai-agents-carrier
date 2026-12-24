//! Teams and users. What a caller may do with them is decided by
//! `carrier_auth::teams`; here names and addresses become ids.

use carrier_auth::directory::User;
use carrier_auth::teams::UserInfo;
use carrier_core::model::{Caller, Permission, TeamRole};
use carrier_core::Error;
use serde::Deserialize;

use super::tool::{say, Ctx, Nothing, Outcome, Tool};

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("who_am_i", Permission::Read, who_am_i),
        Tool::new("list_teams", Permission::Read, list_teams),
        Tool::new("list_users", Permission::Read, list_users),
        Tool::new("create_team", Permission::Write, create),
        Tool::new("rename_team", Permission::Write, rename),
        Tool::new("delete_team", Permission::Delete, delete),
        Tool::new("set_team_member", Permission::Write, set_member),
        Tool::new("remove_team_member", Permission::Delete, remove_member),
    ]
}

/// Candidates named when a query fits several.
const SHOWN: usize = 15;

/// `Name <email> (id: sub)`.
pub fn label(sub: &str, name: Option<&str>, email: Option<&str>) -> String {
    let filled = |text: Option<&str>| text.filter(|text| !text.is_empty()).map(str::to_owned);
    let (name, email) = (filled(name), filled(email));
    let shown = name.or_else(|| email.clone()).unwrap_or_else(|| sub.to_owned());
    let address = email.filter(|email| *email != shown).map(|email| format!(" <{email}>")).unwrap_or_default();
    format!("{shown}{address} (id: {sub})")
}

fn user_label(user: &UserInfo) -> String {
    label(&user.sub, user.name.as_deref(), user.email.as_deref())
}

fn listed<T>(items: &[T], label: impl Fn(&T) -> String) -> String {
    let shown: Vec<String> = items.iter().take(SHOWN).map(label).collect();
    let more = items.len().saturating_sub(SHOWN);
    let more = if more > 0 { format!(" (and {more} more)") } else { String::new() };
    shown.join(", ") + &more
}

/// Those with a field that is `query`, else those with one that contains it.
fn best<T>(items: Vec<T>, query: &str, fields: impl Fn(&T) -> Vec<String>) -> Vec<T> {
    let query = query.trim().to_lowercase();
    let (exact, others): (Vec<T>, Vec<T>) =
        items.into_iter().partition(|item| fields(item).iter().any(|field| field.to_lowercase() == query));
    if !exact.is_empty() {
        return exact;
    }
    others.into_iter().filter(|item| fields(item).iter().any(|field| field.to_lowercase().contains(&query))).collect()
}

fn user_fields(user: &UserInfo) -> Vec<String> {
    [user.email.clone(), user.name.clone(), Some(user.sub.clone())].into_iter().flatten().collect()
}

pub struct TeamRef {
    pub id: String,
    pub name: String,
}

/// A team by id, or by name among those the caller sees.
pub async fn team(ctx: &Ctx, query: &str) -> Outcome<TeamRef> {
    let query = query.trim();
    if query.is_empty() {
        return say("Say which team (its name or id).");
    }
    if let Some(team) = ctx.app.directory.team(query).await? {
        return Ok(TeamRef { id: team.id, name: team.name });
    }
    let visible = ctx.app.teams.list(&ctx.caller).await?;
    let render = |team: &TeamRef| format!("{} (id: {})", team.name, team.id);
    let known: Vec<TeamRef> = visible.iter().map(|t| TeamRef { id: t.id.clone(), name: t.name.clone() }).collect();
    let all = if known.is_empty() { "none".into() } else { listed(&known, render) };
    let mut matches = best(known, query, |team| vec![team.name.clone()]);
    match matches.len() {
        0 => say(format!("Team '{query}' not found. Teams you can see: {all}")),
        1 => Ok(matches.swap_remove(0)),
        _ => say(format!("Ambiguous team '{query}' — matches: {}", listed(&matches, render))),
    }
}

/// The one user `query` means among `users`; `unknown` when there is none.
pub fn one_user(users: Vec<UserInfo>, query: &str, unknown: &str) -> Outcome<UserInfo> {
    let mut matches = best(users, query, user_fields);
    match matches.len() {
        0 => say(unknown),
        1 => Ok(matches.swap_remove(0)),
        _ => say(format!(
            "Ambiguous user '{query}' — matches: {}. Use the email or id.",
            listed(&matches, user_label)
        )),
    }
}

/// A user by id, or by address or name among those the caller may list: a
/// team admin cannot find out who is in another team.
async fn user(ctx: &Ctx, query: &str) -> Outcome<User> {
    let query = query.trim();
    if query.is_empty() {
        return say("Say which user (their email, name or id).");
    }
    if let Some(user) = ctx.app.directory.user(query).await? {
        return Ok(user);
    }
    let unknown = format!(
        "User '{query}' not found among the users you can manage. A user is known to carrier only after their first \
         sign-in; list_users shows who is."
    );
    let found = one_user(ctx.app.teams.users(&ctx.caller).await?, query, &unknown)?;
    let user = ctx.app.directory.user(&found.sub).await?;
    user.map_or_else(|| say(unknown), Ok)
}

fn role(role: TeamRole) -> &'static str {
    match role {
        TeamRole::Member => "member",
        TeamRole::Admin => "admin",
    }
}

async fn who_am_i(ctx: Ctx, _: Nothing) -> Outcome {
    let subject = match &ctx.caller {
        Caller::System => {
            return say(
                "No caller identity is bound (authentication is off, or this is the platform itself): every team and \
                 visibility check passes.",
            )
        }
        Caller::ApiKey { .. } => {
            return say(
                "Calling with the shared management API key: no user identity, not a super admin and in no team. Sees \
                 public resources only and cannot manage teams or users.",
            )
        }
        Caller::User { subject, .. } => subject,
    };
    let mut lines =
        vec![format!("You are {}.", label(&subject.id, subject.name.as_deref(), subject.email.as_deref()))];
    lines.push(if subject.is_super_admin {
        "Super admin: yes — may manage every team, user and resource.".into()
    } else {
        "Super admin: no.".into()
    });
    let mut manages = subject.is_super_admin;
    match &subject.team {
        Some((id, of_team)) => {
            let names = ctx.app.directory.team_names().await?;
            let name = names.get(id).unwrap_or(id);
            lines.push(format!("Team: {name} (id: {id}), role: {}.", role(*of_team)));
            if *of_team == TeamRole::Admin {
                manages = true;
                lines.push(
                    "As its team admin you may add users who are in no team to it as members, remove its members, and \
                     change who can see resources shared with it. Making or removing a team admin is a super admin's \
                     call."
                        .into(),
                );
            }
        }
        None => lines.push("Team: none.".into()),
    }
    if !manages {
        lines.push("You may not manage teams or users.".into());
    }
    Ok(lines.join("\n"))
}

async fn list_teams(ctx: Ctx, _: Nothing) -> Outcome {
    let teams = ctx.app.teams.list(&ctx.caller).await?;
    if teams.is_empty() {
        return say("No teams visible to you.");
    }
    let mut lines = Vec::new();
    for team in &teams {
        lines.push(format!("- **{}** (id: {}) — {} member(s)", team.name, team.id, team.members.len()));
        let member = |m: &carrier_auth::teams::MemberInfo| {
            format!("  - {}: {}", label(&m.sub, m.name.as_deref(), m.email.as_deref()), role(m.role))
        };
        lines.extend(team.members.iter().map(member));
    }
    Ok(lines.join("\n"))
}

#[derive(Deserialize)]
struct ListUsers {
    query: String,
}

async fn list_users(ctx: Ctx, args: ListUsers) -> Outcome {
    let searched = !args.query.trim().is_empty();
    let mut users = ctx.app.teams.users(&ctx.caller).await?;
    if searched {
        users = best(users, &args.query, user_fields);
    }
    if users.is_empty() {
        return say(if searched { format!("No users match '{}'.", args.query) } else { "No users found.".into() });
    }
    let line = |user: &UserInfo| {
        let place = user.team.as_ref().map_or_else(
            || "in no team".to_owned(),
            |team| format!("{} of team '{}'", role(team.role), team.name.as_ref().unwrap_or(&team.id)),
        );
        let flag = if user.is_super_admin { ", super admin" } else { "" };
        format!("- {}: {place}{flag}", user_label(user))
    };
    Ok(users.iter().map(line).collect::<Vec<_>>().join("\n"))
}

#[derive(Deserialize)]
struct Create {
    name: String,
}

async fn create(ctx: Ctx, args: Create) -> Outcome {
    match ctx.app.teams.create(&ctx.caller, &args.name).await {
        Err(conflict @ Error::Conflict(_)) => {
            let name = args.name.trim();
            match ctx.app.directory.teams().await?.into_iter().find(|team| team.name == name) {
                Some(team) => {
                    Ok(format!("Team '{}' already exists (id: {}); nothing changed.", team.name, team.id))
                }
                None => Err(conflict.into()),
            }
        }
        made => made.map(|team| format!("Team '{}' created (id: {}).", team.name, team.id)).map_err(Into::into),
    }
}

#[derive(Deserialize)]
struct Rename {
    team: String,
    new_name: String,
}

async fn rename(ctx: Ctx, args: Rename) -> Outcome {
    let old = team(&ctx, &args.team).await?;
    let renamed = ctx.app.teams.rename(&ctx.caller, &old.id, &args.new_name).await?;
    if renamed.name == old.name {
        return Ok(format!("Team '{}' already has that name; nothing changed.", old.name));
    }
    Ok(format!("Team '{}' renamed to '{}' (id: {}).", old.name, renamed.name, old.id))
}

#[derive(Deserialize)]
struct Which {
    team: String,
}

async fn delete(ctx: Ctx, args: Which) -> Outcome {
    let team = team(&ctx, &args.team).await?;
    ctx.app.teams.delete(&ctx.caller, &team.id).await?;
    Ok(format!("Team '{}' (id: {}) deleted; its members are now in no team.", team.name, team.id))
}

#[derive(Deserialize)]
struct SetMember {
    user: String,
    team: String,
    role: String,
}

fn known(user: &User) -> String {
    label(&user.sub, user.name.as_deref(), user.email.as_deref())
}

async fn set_member(ctx: Ctx, args: SetMember) -> Outcome {
    let wanted = match args.role.trim().to_lowercase().as_str() {
        "" | "member" => TeamRole::Member,
        "admin" => TeamRole::Admin,
        other => return say(format!("Unknown role '{other}'; expected one of: member, admin.")),
    };
    let team = team(&ctx, &args.team).await?;
    let user = user(&ctx, &args.user).await?;
    let before = user.membership();
    ctx.app.teams.set_member(&ctx.caller, &team.id, &user.sub, Some(role(wanted))).await?;
    let (who, now) = (known(&user), role(wanted));
    if before == Some((team.id.as_str(), wanted)) {
        return Ok(format!("{who} is already {now} of team '{}'; nothing changed.", team.name));
    }
    let was = match before {
        Some((id, of_team)) => {
            let names = ctx.app.directory.team_names().await?;
            format!("{} of team '{}'", role(of_team), names.get(id).map_or(id, String::as_str))
        }
        None => "in no team".into(),
    };
    Ok(format!("{who} is now {now} of team '{}' (was: {was}).", team.name))
}

#[derive(Deserialize)]
struct RemoveMember {
    user: String,
    team: String,
}

async fn remove_member(ctx: Ctx, args: RemoveMember) -> Outcome {
    let team = team(&ctx, &args.team).await?;
    let user = user(&ctx, &args.user).await?;
    let elsewhere = user.membership().is_none_or(|(id, _)| id != team.id);
    // Asked first in any case: it refuses callers who do not manage the team.
    match ctx.app.teams.remove_member(&ctx.caller, &team.id, &user.sub).await {
        Err(Error::Forbidden(why)) => say(format!("Refused: {why}")),
        _ if elsewhere => {
            Ok(format!("{} is not a member of team '{}'; nothing changed.", known(&user), team.name))
        }
        removed => {
            removed?;
            Ok(format!("{} removed from team '{}'; they are now in no team.", known(&user), team.name))
        }
    }
}

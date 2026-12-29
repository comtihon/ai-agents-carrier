use carrier_auth::access::Resource;
use carrier_auth::visibility::{require_super_admin, team_of};
use carrier_core::model::{Caller, ResourceKind, TeamRole};
use carrier_core::ports::UsageKind;
use carrier_core::{json, Error, Object, Result, Value};

use super::runs::{run_totals, WORK};
use super::Statistics;
use crate::bucket::UsageBucket;
use crate::scene::{ranked, sum_by, tokens_of, total, Known, Question, Scene};
use crate::Tokens;

const TOP: usize = 10;

impl Statistics {
    /// `events`: the workflows every event triggers.
    pub async fn team(&self, caller: &Caller, asked: Question, id: &str, events: &[Vec<String>]) -> Result<Object> {
        let role = caller.subject().and_then(|s| s.team.as_ref()).filter(|(team, _)| team == id).map(|(_, role)| *role);
        let is_super_admin = require_super_admin(caller, "").is_ok();
        let missing = || Error::NotFound(format!("Team '{id}' not found"));
        if role.is_none() && !is_super_admin {
            return Err(missing());
        }
        let team = self.directory.team(id).await?.ok_or_else(missing)?;
        let sees_people = is_super_admin || role == Some(TeamRole::Admin);

        let scene = Scene::new(&self.ledger, &self.catalog, caller, asked).await?;
        let agents = scene.known(ResourceKind::Agent).await?;
        let theirs = |item: &Resource| team_of(&item.ownership) == Some(id);
        let shared = |known: &Known| known.visible().filter(|item| theirs(item)).count();
        let is_theirs = |known: &Known, wanted: &str| known.visible().any(|item| item.id == wanted && theirs(item));
        let counts = json!({
            "members": self.directory.members(id).await?.len(),
            "agents": shared(&agents),
            "workflows": shared(&scene.workflows),
            "scripts": shared(&scene.known(ResourceKind::Script).await?),
            "datasources": shared(&scene.known(ResourceKind::DataSource).await?),
            "events": events.iter().filter(|w| w.iter().any(|w| is_theirs(&scene.workflows, w))).count(),
        });

        // What a deleted workflow used stays the team's, without its name.
        let window = &scene.window;
        let kinds = [UsageKind::Run, UsageKind::Agent, UsageKind::Llm, UsageKind::Chat];
        let mut all = self.ledger.read(&kinds, window).await?;
        all.retain(|bucket| match &bucket.key.workflow_id {
            Some(workflow) if scene.workflows.exists(workflow) => scene.workflows.name(workflow).is_some(),
            _ => true,
        });
        let of_team = |bucket: &&UsageBucket| match &bucket.key.workflow_id {
            Some(workflow) if scene.workflows.exists(workflow) => is_theirs(&scene.workflows, workflow),
            _ => bucket.key.team_id.as_deref() == Some(id),
        };
        let used: Vec<_> = all.iter().filter(of_team).collect();
        let of = |kinds: &'static [UsageKind]| used.iter().copied().filter(move |b| kinds.contains(&b.key.kind));
        let runs = sum_by(of(&[UsageKind::Run]), |key| key.workflow_id.clone());
        let workflows = sum_by(of(&WORK), |key| key.workflow_id.clone()).into_iter().filter_map(|(id, sum)| {
            let named = scene.workflows.name(&id).filter(|named| !named.deleted)?;
            let runs = runs.get(&id).map_or(0, |sum| sum.count);
            let row = json!({ "id": id, "name": named.name, "tokens": Tokens::from(sum), "runs": runs });
            Some((tokens_of(&sum), id, row))
        });
        let agents = sum_by(of(&[UsageKind::Agent]), |key| key.agent_id.clone()).into_iter().filter_map(|(id, sum)| {
            let named = agents.name(&id).filter(|named| !named.deleted)?;
            let row = json!({ "id": id, "name": named.name, "tokens": Tokens::from(sum), "steps": sum.count });
            Some((tokens_of(&sum), id, row))
        });
        let (workflows, agents) = (ranked(workflows.collect(), TOP), ranked(agents.collect(), TOP));
        let people = if sees_people { Some(self.people(id, &all, &scene).await?) } else { None };
        Ok(scene.answer(json!({
            "team": { "id": team.id, "name": team.name },
            "can_see_people": sees_people,
            "counts": counts,
            "runs": run_totals(of(&[UsageKind::Run])),
            "tokens": Tokens::from(total(of(&[UsageKind::Agent, UsageKind::Llm, UsageKind::Chat]))),
            "chat_tokens": Tokens::from(total(of(&[UsageKind::Chat]))),
            "agents": agents, "workflows": workflows, "people": people,
        })))
    }

    /// What each member used: their chats and the runs they started, of
    /// workflows the caller may see.
    async fn people(&self, id: &str, used: &[UsageBucket], scene: &Scene<'_>) -> Result<Vec<Value>> {
        let known = |b: &&UsageBucket| b.key.workflow_id.as_ref().is_none_or(|w| scene.workflows.name(w).is_some());
        let rows = self.directory.members(id).await?.into_iter().map(|user| {
            let of = |kinds: &'static [UsageKind]| {
                let theirs = |b: &&UsageBucket| b.key.user_id.as_ref() == Some(&user.sub);
                total(used.iter().filter(known).filter(theirs).filter(move |b| kinds.contains(&b.key.kind)))
            };
            let spent = of(&[UsageKind::Agent, UsageKind::Llm, UsageKind::Chat]);
            let row = json!({
                "sub": user.sub, "name": user.name, "role": user.team_role.unwrap_or(TeamRole::Member),
                "runs": of(&[UsageKind::Run]).count, "tokens": Tokens::from(spent),
                "chat_tokens": Tokens::from(of(&[UsageKind::Chat])),
            });
            (tokens_of(&spent), user.sub.clone(), row)
        });
        Ok(ranked(rows.collect(), usize::MAX))
    }
}
